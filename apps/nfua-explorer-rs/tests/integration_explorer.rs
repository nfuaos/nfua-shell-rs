//! Fenced integration + live X11 XTEST interactive test suite for `nfua-explorer-rs`.
//!
//! Strictly isolated on private Xvfb displays `:205..:209`, with `prlimit --core=1:1`,
//! isolated `HOME`, `XDG_CONFIG_HOME`, `XDG_RUNTIME_DIR`, and `NFUA_EXPLORER_FENCE`
//! pointing inside `/tmp/nfua-explorer-test-*`. Never touches `:0` or user files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::shm_surface::{PhysicalKeys, XK_RETURN, XK_UP};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, InputFocus, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, MOTION_NOTIFY_EVENT};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

const XK_CONTROL_L: u32 = 0xffe3;
const XK_SHIFT_L: u32 = 0xffe1;
const XK_ALT_L: u32 = 0xffe9;
const XK_F2: u32 = 0xffbf;

struct ProcGuard(Option<Child>);
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let pid = c.id() as libc::pid_t;
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(800) {
                if let Ok(Some(_)) = c.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct DirGuard(PathBuf);
impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn free_display(start: u32) -> u32 {
    for d in start..=209 {
        if !PathBuf::from(format!("/tmp/.X{d}-lock")).exists()
            && !PathBuf::from(format!("/tmp/.X11-unix/X{d}")).exists()
        {
            return d;
        }
    }
    for d in 205..start {
        if !PathBuf::from(format!("/tmp/.X{d}-lock")).exists()
            && !PathBuf::from(format!("/tmp/.X11-unix/X{d}")).exists()
        {
            return d;
        }
    }
    panic!("no free Xvfb display in :205..:209");
}

fn spawn_xvfb(disp_n: u32) -> ProcGuard {
    let disp = format!(":{disp_n}");
    let child = Command::new("Xvfb")
        .args([&disp, "-screen", "0", "3840x2160x24", "-dpi", "96", "-noreset", "-nolisten", "tcp"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn Xvfb");
    let guard = ProcGuard(Some(child));
    let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{disp_n}"));
    let t0 = Instant::now();
    while !xsock.exists() && t0.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(xsock.exists(), "Xvfb :{disp_n} failed to start");
    guard
}

fn wait_pong(sock: &Path) {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        if matches!(ipc::ask(sock, "PING", Duration::from_millis(200)), AskResult::Reply(ref r) if r == "PONG") {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("explorer daemon did not answer PING at {}", sock.display());
}

fn xtest_key(conn: &RustConnection, code: u8) {
    let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, code, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, code, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(35));
}

fn xtest_combo(conn: &RustConnection, mods: &[u8], key: u8) {
    for &m in mods {
        let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, m, 0, x11rb::NONE, 0, 0, 0);
    }
    let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, key, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, key, 0, x11rb::NONE, 0, 0, 0);
    for &m in mods.iter().rev() {
        let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, m, 0, x11rb::NONE, 0, 0, 0);
    }
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(60));
}

fn xtest_click(conn: &RustConnection, root: u32, x: i16, y: i16, btn: u8) {
    let _ = conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x, y, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(25));
    let _ = conn.xtest_fake_input(BUTTON_PRESS_EVENT, btn, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(BUTTON_RELEASE_EVENT, btn, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(60));
}

#[test]
fn test_explorer_daemon_500_files_filter_views_menu_shot_and_shm_drop() {
    let disp_n = free_display(205);
    let disp = format!(":{disp_n}");
    let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-int1-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let _dir_guard = DirGuard(tmp.clone());

    let rt = tmp.join("rt");
    let cfg_dir = tmp.join("cfg");
    let dir = tmp.join("files");
    fs::create_dir_all(&rt).unwrap();
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("StudioApp.AppImage"), b"appimage").unwrap();
    for i in 0..500 {
        fs::write(dir.join(format!("item_{i:04}.txt")), b"hello").unwrap();
    }

    let _xvfb = spawn_xvfb(disp_n);
    let sock = rt.join("explorer.sock");
    let shot = tmp.join("explorer.png");
    let mshot = tmp.join("explorer_menu.png");
    let bin = env!("CARGO_BIN_EXE_nfua-explorer-rs");

    let mut daemon = ProcGuard(Some(
        Command::new("prlimit")
            .args(["--core=1:1", bin, "--daemon"])
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg_dir)
            .env("XDG_DATA_HOME", tmp.join("data"))
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_LOCALE", "en")
            .env("LANG", "C.UTF-8")
            .env("LC_ALL", "C.UTF-8")
            .env("NFUA_EXPLORER_SERVER", &sock)
            .env("NFUA_EXPLORER_FENCE", &tmp)
            .env("NFUA_HARNESS", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn explorer"),
    ));

    wait_pong(&sock);

    // 1. Open 501-item directory
    let AskResult::Reply(r) = ipc::ask(&sock, &format!("OPEN\t{}", dir.display()), Duration::from_secs(3)) else {
        panic!("OPEN failed");
    };
    assert!(r.starts_with("OK "), "unexpected OPEN reply: {r}");

    let AskResult::Reply(st1) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS1");
    };
    let j1: serde_json::Value = serde_json::from_str(&st1).unwrap();
    assert_eq!(j1["entries"], 501);
    assert!(j1["last_load_ms"].as_f64().unwrap() < 200.0);

    // 2. Live filter
    assert!(matches!(ipc::ask(&sock, "FILTER AppImage", Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    let AskResult::Reply(stf) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUSf");
    };
    let jf: serde_json::Value = serde_json::from_str(&stf).unwrap();
    assert_eq!(jf["filtered"], 1);

    // 3. Clear filter + Screenshot + Context Menu shot + SHM drop on HIDE
    assert!(matches!(ipc::ask(&sock, "FILTER ", Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    assert!(matches!(ipc::ask(&sock, &format!("SHOT {}", shot.display()), Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    assert!(matches!(ipc::ask(&sock, &format!("MENU_SHOT file {}", mshot.display()), Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    assert!(shot.is_file() && fs::metadata(&shot).unwrap().len() > 2000);
    assert!(mshot.is_file() && fs::metadata(&mshot).unwrap().len() > 1500);

    // 4. Fence enforcement rejects outside paths
    let AskResult::Reply(r_fence) = ipc::ask(&sock, "PROPS:COPY\t/etc/hosts", Duration::from_secs(2)) else {
        panic!("PROPS:COPY fence check");
    };
    assert!(r_fence.starts_with("ERR "), "expected fence refusal, got: {r_fence}");

    // 5. HIDE drops SHM to 0 bytes
    assert!(matches!(ipc::ask(&sock, "HIDE", Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    let AskResult::Reply(st2) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS2");
    };
    let j2: serde_json::Value = serde_json::from_str(&st2).unwrap();
    assert_eq!(j2["shm_bytes"], 0);

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
}

fn write_gradient_png(path: &Path, w: u32, h: u32, top: (u8, u8, u8), bot: (u8, u8, u8)) {
    let f = fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(f, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let t = y as f32 / (h.max(1) - 1).max(1) as f32;
        let r = (top.0 as f32 * (1.0 - t) + bot.0 as f32 * t).round() as u8;
        let g = (top.1 as f32 * (1.0 - t) + bot.1 as f32 * t).round() as u8;
        let b = (top.2 as f32 * (1.0 - t) + bot.2 as f32 * t).round() as u8;
        for x in 0..w {
            // Crisp accent sun/stripe so thumbnail visually pops inside the see-through folder
            let cx = x as i32 - (w as i32) * 3 / 4;
            let cy = y as i32 - (h as i32) / 3;
            let in_sun = cx * cx + cy * cy < ((w as i32) / 6).pow(2);
            if in_sun {
                data.extend_from_slice(&[255, 240, 140, 255]);
            } else {
                data.extend_from_slice(&[r, g, b, 255]);
            }
        }
    }
    writer.write_image_data(&data).unwrap();
}

#[test]
fn test_explorer_ux_polish_up_drive_props_ctx_menus_and_seethrough_folders() {
    let disp_n = free_display(207);
    let disp = format!(":{disp_n}");
    let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-polish-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let _dir_guard = DirGuard(tmp.clone());

    let rt = tmp.join("rt");
    let cfg_dir = tmp.join("cfg");
    let mnt_d = tmp.join("mnt/DataDisk");
    let mnt_e = tmp.join("mnt/Backup");
    let photos = mnt_d.join("Vacation Photos");
    let walls = mnt_d.join("Wallpapers");
    let art = mnt_d.join("Pixel Art");
    let empty_dir = mnt_d.join("Empty Folder");
    fs::create_dir_all(&rt).unwrap();
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(&photos).unwrap();
    fs::create_dir_all(&walls).unwrap();
    fs::create_dir_all(&art).unwrap();
    fs::create_dir_all(&empty_dir).unwrap();
    fs::create_dir_all(&mnt_e).unwrap();

    // Seed colorful PNGs inside folders for see-through folder previews
    write_gradient_png(&photos.join("cover.png"), 128, 96, (25, 130, 245), (15, 45, 120));
    write_gradient_png(&photos.join("sunset.png"), 128, 96, (245, 95, 45), (120, 25, 70));
    write_gradient_png(&photos.join("meadow.png"), 128, 96, (40, 195, 110), (15, 85, 50));

    write_gradient_png(&walls.join("aurora.png"), 128, 96, (20, 210, 175), (45, 35, 140));
    write_gradient_png(&walls.join("cyber.png"), 128, 96, (220, 45, 165), (40, 20, 95));

    write_gradient_png(&art.join("cover.png"), 128, 96, (240, 60, 60), (245, 175, 35));

    fs::write(mnt_d.join("notes.txt"), b"hello explorer polish\n").unwrap();
    fs::write(mnt_d.join("bundle.zip"), b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00").unwrap();

    // Fake drives JSON (System C:, DataDisk D:, Backup E:)
    let fake_drives = tmp.join("fake_drives.json");
    let fake_json = serde_json::json!({
        "local": [
            {
                "key": "/",
                "label": "System",
                "mount": "/",
                "dev": "/dev/nvme0n1p2",
                "fstype": "ext4",
                "kind": "os",
                "total": 1_500_000_000_000u64,
                "free": 820_000_000_000u64
            },
            {
                "key": "uuid-data-disk",
                "label": "DataDisk",
                "mount": mnt_d.display().to_string(),
                "dev": "/dev/sda1",
                "fstype": "ext4",
                "kind": "fixed",
                "total": 4_000_000_000_000u64,
                "free": 1_360_000_000_000u64
            },
            {
                "key": "uuid-backup-disk",
                "label": "Backup",
                "mount": mnt_e.display().to_string(),
                "dev": "/dev/sdb1",
                "fstype": "ext4",
                "kind": "fixed",
                "total": 2_000_000_000_000u64,
                "free": 940_000_000_000u64
            }
        ],
        "network": []
    });
    fs::write(&fake_drives, serde_json::to_vec_pretty(&fake_json).unwrap()).unwrap();

    let _xvfb = spawn_xvfb(disp_n);
    let sock = rt.join("explorer_polish.sock");
    let bin = env!("CARGO_BIN_EXE_nfua-explorer-rs");

    let mut daemon = ProcGuard(Some(
        Command::new("prlimit")
            .args(["--core=1:1", bin, mnt_d.to_str().unwrap()])
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg_dir)
            .env("XDG_DATA_HOME", tmp.join("data"))
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_LOCALE", "en")
            .env("LANG", "C.UTF-8")
            .env("LC_ALL", "C.UTF-8")
            .env("NFUA_EXPLORER_SERVER", &sock)
            .env("NFUA_EXPLORER_FENCE", &tmp)
            .env("NFUA_HARNESS", "1")
            .env("NFUA_EXPLORER_FAKE_DRIVES", &fake_drives)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn explorer"),
    ));

    wait_pong(&sock);
    std::thread::sleep(Duration::from_millis(250));

    // 1. Verify title & Up from subfolder -> drive root -> My PC via real XTEST Alt+Up!
    let AskResult::Reply(st_d) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS drive root");
    };
    let jd: serde_json::Value = serde_json::from_str(&st_d).unwrap();
    assert_eq!(jd["location"], "dir");
    assert_eq!(jd["windows"][0]["title"], "DataDisk (D:)");
    let win_id = jd["windows"][0]["id"].as_u64().unwrap() as u32;

    // Navigate into D:\Vacation Photos, then Alt+Up -> D:\, then Alt+Up -> My PC!
    let AskResult::Reply(ro) = ipc::ask(&sock, &format!("OPEN\t{}", photos.display()), Duration::from_secs(2)) else {
        panic!("OPEN photos");
    };
    assert!(ro.starts_with("OK "));

    let (conn, _scr_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let pkeys = PhysicalKeys::from_connection(&conn);
    let _ = conn.set_input_focus(InputFocus::PARENT, win_id, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(80));

    let kc_alt = pkeys.code_for_keysym(XK_ALT_L).expect("Alt keycode");
    let kc_up = pkeys.code_for_keysym(XK_UP).expect("Up keycode");

    // Alt+Up from D:\Vacation Photos -> D:\
    xtest_combo(&conn, &[kc_alt], kc_up);
    std::thread::sleep(Duration::from_millis(140));
    let AskResult::Reply(st_up1) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS up1");
    };
    let ju1: serde_json::Value = serde_json::from_str(&st_up1).unwrap();
    assert_eq!(ju1["location"], "dir");
    assert_eq!(ju1["path"], mnt_d.display().to_string());
    assert_eq!(ju1["windows"][0]["title"], "DataDisk (D:)");

    // Alt+Up from D:\ root -> MUST go to My PC (NOT tmp/mnt!)
    xtest_combo(&conn, &[kc_alt], kc_up);
    std::thread::sleep(Duration::from_millis(140));
    let AskResult::Reply(st_up2) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS up2");
    };
    let ju2: serde_json::Value = serde_json::from_str(&st_up2).unwrap();
    assert_eq!(
        ju2["location"], "pc",
        "Alt+Up from drive root D:\\ MUST navigate to My PC, got: {ju2}"
    );
    assert_eq!(ju2["windows"][0]["title"], "My PC");

    // 2. Drive Properties proof PNG (pie chart + Disk Cleanup + Change drive letter) & live letter change!
    let shot_props = tmp.join("shot_rs_drive_props.png");
    let AskResult::Reply(rp) = ipc::ask(&sock, &format!("PROPS_SHOT drive {}", shot_props.display()), Duration::from_secs(3)) else {
        panic!("PROPS_SHOT");
    };
    assert_eq!(rp, "OK");
    assert!(shot_props.is_file() && fs::metadata(&shot_props).unwrap().len() > 4000);

    // 3. Rich Context Menu proof PNG (drive menu + folder/bg/sidebar menus)
    let shot_ctx_drive = tmp.join("shot_rs_ctx_menu.png");
    let shot_ctx_bg = tmp.join("shot_rs_ctx_bg.png");
    let shot_ctx_sidebar = tmp.join("shot_rs_ctx_sidebar.png");
    assert!(matches!(
        ipc::ask(&sock, &format!("MENU_SHOT drive {}", shot_ctx_drive.display()), Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    assert!(matches!(
        ipc::ask(&sock, &format!("MENU_SHOT bg {}", shot_ctx_bg.display()), Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    assert!(matches!(
        ipc::ask(&sock, &format!("MENU_SHOT sidebar {}", shot_ctx_sidebar.display()), Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    assert!(fs::metadata(&shot_ctx_drive).unwrap().len() > 2500);
    assert!(fs::metadata(&shot_ctx_bg).unwrap().len() > 2000);
    assert!(fs::metadata(&shot_ctx_sidebar).unwrap().len() > 2000);

    // 4. See-through folder thumbnails at 200% HiDPI in Large Icons view
    let AskResult::Reply(ro2) = ipc::ask(&sock, &format!("OPEN\t{}", mnt_d.display()), Duration::from_secs(2)) else {
        panic!("OPEN mnt_d");
    };
    assert!(ro2.starts_with("OK "));
    assert!(matches!(
        ipc::ask(&sock, "VIEW large", Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    let shot_folders = tmp.join("shot_rs_seethrough_folders.png");
    assert!(matches!(
        ipc::ask(&sock, &format!("SHOT {}", shot_folders.display()), Duration::from_secs(3)),
        AskResult::Reply(ref r) if r == "OK"
    ));
    assert!(shot_folders.is_file() && fs::metadata(&shot_folders).unwrap().len() > 5000);

    // Change drive letter D: -> G:, verify drives.json + config.json + title + G: address!
    let AskResult::Reply(rset) = ipc::ask(&sock, "PROPS:SET_LETTER\tuuid-data-disk\x1fG", Duration::from_secs(2)) else {
        panic!("PROPS:SET_LETTER");
    };
    assert_eq!(rset, "OK G");
    let AskResult::Reply(st_g) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS after letter change");
    };
    let jg: serde_json::Value = serde_json::from_str(&st_g).unwrap();
    assert_eq!(jg["windows"][0]["title"], "DataDisk (G:)");

    let drives_json_path = cfg_dir.join("nfua/explorer/drives.json");
    assert!(drives_json_path.is_file(), "drives.json must be written on letter change");
    let drives_doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(&drives_json_path).unwrap()).unwrap();
    assert_eq!(drives_doc["letters"]["uuid-data-disk"], "G");

    // Verify NAV_UP IPC from renamed G:\ root STILL goes to My PC
    assert!(matches!(ipc::ask(&sock, "NAV_UP", Duration::from_secs(2)), AskResult::Reply(ref r) if r == "OK"));
    std::thread::sleep(Duration::from_millis(120));
    let AskResult::Reply(st_up3) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS up3");
    };
    let ju3: serde_json::Value = serde_json::from_str(&st_up3).unwrap();
    assert_eq!(ju3["location"], "pc");
    assert_eq!(ju3["windows"][0]["title"], "My PC");

    // Open by typed drive letter "G:" -> returns to DataDisk (G:)
    let AskResult::Reply(rog) = ipc::ask(&sock, "OPEN\tG:", Duration::from_secs(2)) else {
        panic!("OPEN G:");
    };
    assert!(rog.starts_with("OK "));
    let AskResult::Reply(st_og) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS G:");
    };
    let jog: serde_json::Value = serde_json::from_str(&st_og).unwrap();
    assert_eq!(jog["path"], mnt_d.display().to_string());

    // Verify PROPS:LETTER alias works identically to PROPS:SET_LETTER
    let AskResult::Reply(rlet) = ipc::ask(&sock, "PROPS:LETTER\tuuid-data-disk\x1fH", Duration::from_secs(2)) else {
        panic!("PROPS:LETTER");
    };
    assert_eq!(rlet, "OK H");

    // Optionally persist proof PNGs when requested by verification harness
    if let Ok(proof_dir) = std::env::var("NFUA_EXPLORER_SAVE_PROOFS") {
        let pd = PathBuf::from(proof_dir);
        let _ = fs::create_dir_all(&pd);
        let _ = fs::copy(&shot_props, pd.join("shot_rs_drive_props.png"));
        let _ = fs::copy(&shot_ctx_drive, pd.join("shot_rs_ctx_menu.png"));
        let _ = fs::copy(&shot_folders, pd.join("shot_rs_seethrough_folders.png"));
    }

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
}

#[test]
fn test_explorer_live_xtest_tabs_rename_undo_copy_paste_and_archive() {
    let disp_n = free_display(206);
    let disp = format!(":{disp_n}");
    let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-xtest-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let _dir_guard = DirGuard(tmp.clone());

    let rt = tmp.join("rt");
    let cfg_dir = tmp.join("cfg");
    let work = tmp.join("work");
    let dest = tmp.join("dest");
    fs::create_dir_all(&rt).unwrap();
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&dest).unwrap();
    fs::write(work.join("alpha.txt"), b"hello alpha").unwrap();
    fs::write(work.join("beta.txt"), b"hello beta").unwrap();

    let _xvfb = spawn_xvfb(disp_n);
    let sock = rt.join("explorer_xtest.sock");
    let bin = env!("CARGO_BIN_EXE_nfua-explorer-rs");

    // Verify --keys CLI contract (works with no running Explorer)
    let keys_out = Command::new(bin)
        .args(["--keys", "--json"])
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .output()
        .expect("run --keys");
    assert!(keys_out.status.success());
    let keys_json: serde_json::Value = serde_json::from_slice(&keys_out.stdout).unwrap();
    assert!(keys_json.get("show_hidden").is_some());
    assert!(keys_json.get("resolve_convert_menu").is_some());

    let mut daemon = ProcGuard(Some(
        Command::new("prlimit")
            .args(["--core=1:1", bin, work.to_str().unwrap()])
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg_dir)
            .env("XDG_DATA_HOME", tmp.join("data"))
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_LOCALE", "en")
            .env("LANG", "C.UTF-8")
            .env("LC_ALL", "C.UTF-8")
            .env("NFUA_EXPLORER_SERVER", &sock)
            .env("NFUA_EXPLORER_FENCE", &tmp)
            .env("NFUA_HARNESS", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn explorer"),
    ));

    wait_pong(&sock);
    std::thread::sleep(Duration::from_millis(250));

    let AskResult::Reply(st0) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS0");
    };
    let j0: serde_json::Value = serde_json::from_str(&st0).unwrap();
    assert_eq!(j0["entries"], 2);
    assert_eq!(j0["tabs"], 1);
    let win_id = j0["windows"][0]["id"].as_u64().unwrap() as u32;

    // Connect X11 client on private Xvfb to send real XTEST keyboard & mouse events!
    let (conn, scr_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let root = conn.setup().roots[scr_num].root;
    let pkeys = PhysicalKeys::from_connection(&conn);
    let _ = conn.set_input_focus(InputFocus::PARENT, win_id, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(80));

    let kc_ctrl = pkeys.code_for_keysym(XK_CONTROL_L).expect("Ctrl keycode");
    let kc_shift = pkeys.code_for_keysym(XK_SHIFT_L).expect("Shift keycode");
    let kc_t = pkeys.code_for_keysym(b't' as u32).expect("t keycode");
    let kc_w = pkeys.code_for_keysym(b'w' as u32).expect("w keycode");
    let kc_n = pkeys.code_for_keysym(b'n' as u32).expect("n keycode");
    let kc_z = pkeys.code_for_keysym(b'z' as u32).expect("z keycode");
    let kc_f2 = pkeys.code_for_keysym(XK_F2).expect("F2 keycode");
    let kc_ret = pkeys.code_for_keysym(XK_RETURN).expect("Return keycode");
    let kc_x = pkeys.code_for_keysym(b'x' as u32).expect("x keycode");

    // 1. Live XTEST Ctrl+T -> 2 tabs, Ctrl+W -> back to 1 tab
    xtest_combo(&conn, &[kc_ctrl], kc_t);
    std::thread::sleep(Duration::from_millis(120));
    let AskResult::Reply(st_t) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS tab");
    };
    let jt: serde_json::Value = serde_json::from_str(&st_t).unwrap();
    assert_eq!(jt["tabs"], 2, "Ctrl+T should open a second tab");

    xtest_combo(&conn, &[kc_ctrl], kc_w);
    std::thread::sleep(Duration::from_millis(120));
    let AskResult::Reply(st_w) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS close tab");
    };
    let jw: serde_json::Value = serde_json::from_str(&st_w).unwrap();
    assert_eq!(jw["tabs"], 1, "Ctrl+W should close the second tab");

    // 2. Live XTEST Ctrl+Shift+N -> creates "New folder" + enters inline rename -> Return commits
    xtest_combo(&conn, &[kc_ctrl, kc_shift], kc_n);
    std::thread::sleep(Duration::from_millis(120));
    xtest_key(&conn, kc_ret);
    std::thread::sleep(Duration::from_millis(120));
    assert!(work.join("New folder").is_dir(), "Ctrl+Shift+N should create New folder");

    // 3. Live XTEST F2 inline rename -> initial full-folder selection replaced by 'x' -> Return -> Ctrl+Z undo!
    xtest_key(&conn, kc_f2);
    std::thread::sleep(Duration::from_millis(80));
    xtest_key(&conn, kc_x);
    xtest_key(&conn, kc_ret);
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        work.join("x").is_dir() && !work.join("New folder").exists(),
        "F2 inline rename selects full folder name so typing 'x' replaces New folder -> x"
    );

    xtest_combo(&conn, &[kc_ctrl], kc_z);
    std::thread::sleep(Duration::from_millis(150));
    assert!(work.join("New folder").is_dir() && !work.join("x").exists(), "Ctrl+Z should undo rename");

    // 4. Live XTEST click on status bar Large Icons toggle (bottom-right)
    let geom = conn.get_geometry(win_id).unwrap().reply().unwrap();
    let click_x = geom.x + geom.width as i16 - 24;
    let click_y = geom.y + geom.height as i16 - 22;
    xtest_click(&conn, root, click_x, click_y, 1);
    std::thread::sleep(Duration::from_millis(120));
    let AskResult::Reply(st_v) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS view");
    };
    let jv: serde_json::Value = serde_json::from_str(&st_v).unwrap();
    assert_eq!(jv["view"], "large", "Clicking Large Icons toggle should switch to large view");

    // 5. Fenced IPC Copy -> Paste + Compress -> Extract
    let alpha = work.join("alpha.txt");
    let AskResult::Reply(rc) = ipc::ask(&sock, &format!("PROPS:COPY\t{}", alpha.display()), Duration::from_secs(2)) else {
        panic!("PROPS:COPY");
    };
    assert_eq!(rc, "OK COPY 1");
    let AskResult::Reply(rp) = ipc::ask(&sock, &format!("PROPS:PASTE\t{}", dest.display()), Duration::from_secs(2)) else {
        panic!("PROPS:PASTE");
    };
    assert_eq!(rp, "OK PASTE 1");
    let t0 = Instant::now();
    while !dest.join("alpha.txt").is_file() && t0.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(dest.join("alpha.txt").is_file(), "PROPS:PASTE should copy alpha.txt into dest");

    let out_zip = dest.join("pack.zip");
    let AskResult::Reply(rz) = ipc::ask(
        &sock,
        &format!("PROPS:COMPRESS\t{}\x1f{}", out_zip.display(), alpha.display()),
        Duration::from_secs(2),
    ) else {
        panic!("PROPS:COMPRESS");
    };
    assert_eq!(rz, "OK COMPRESS 1");
    let t0 = Instant::now();
    while !out_zip.is_file() && t0.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(out_zip.is_file(), "PROPS:COMPRESS should create pack.zip");

    let ext_out = dest.join("unpacked");
    let AskResult::Reply(re) = ipc::ask(
        &sock,
        &format!("PROPS:EXTRACT\t{}\x1f{}", out_zip.display(), ext_out.display()),
        Duration::from_secs(2),
    ) else {
        panic!("PROPS:EXTRACT");
    };
    assert_eq!(re, "OK EXTRACT 1");
    let t0 = Instant::now();
    while !ext_out.join("alpha.txt").is_file() && t0.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(fs::read_to_string(ext_out.join("alpha.txt")).unwrap(), "hello alpha");

    // 6. Verify SETMANY + PROPS:CFG + newly wired key_table GET/SET parity over live IPC
    let AskResult::Reply(r_sm) = ipc::ask(
        &sock,
        r#"SETMANY {"index_search":false,"autoscroll":false,"menu_tools":false,"sort":"size"}"#,
        Duration::from_secs(2),
    ) else {
        panic!("SETMANY");
    };
    assert!(r_sm.starts_with("OK "), "unexpected SETMANY reply: {r_sm}");
    let AskResult::Reply(r_cfg) = ipc::ask(&sock, "PROPS:CFG", Duration::from_secs(2)) else {
        panic!("PROPS:CFG");
    };
    let cfg_json: serde_json::Value = serde_json::from_str(r_cfg.strip_prefix("OK ").unwrap()).unwrap();
    assert_eq!(cfg_json["index_search"], false);
    assert_eq!(cfg_json["autoscroll"], false);
    assert_eq!(cfg_json["menu_tools"], false);
    assert_eq!(cfg_json["sort"], "size");
    assert!(matches!(
        ipc::ask(&sock, "GET index_search", Duration::from_secs(2)),
        AskResult::Reply(ref r) if r == "OK false"
    ));

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
}

/// Poll STATUS until `ok` likes it.
fn wait_status(sock: &Path, what: &str, ok: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    let t0 = Instant::now();
    let mut last = serde_json::Value::Null;
    while t0.elapsed() < Duration::from_secs(5) {
        if let AskResult::Reply(r) = ipc::ask(sock, "STATUS", Duration::from_secs(2)) {
            last = serde_json::from_str(&r).unwrap();
            if ok(&last) {
                return last;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("{what}: {last}");
}

#[test]
fn test_explorer_live_archive_browsing_open_copy_and_read_only() {
    let disp_n = free_display(208);
    let disp = format!(":{disp_n}");
    let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-arclive-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let _dir_guard = DirGuard(tmp.clone());
    let (rt, cfg_dir, work, dest, src, stub) =
        (tmp.join("rt"), tmp.join("cfg"), tmp.join("work"), tmp.join("dest"), tmp.join("src"), tmp.join("stub"));
    for d in [&rt, &cfg_dir, &work, &dest, &src.join("docs"), &stub] {
        fs::create_dir_all(d).unwrap();
    }
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&rt, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(src.join("docs/guide.md"), b"# guide").unwrap();
    fs::write(src.join("note one.txt"), b"a note").unwrap();
    let arc = work.join("bundle.tar.gz");
    let st = Command::new("tar").arg("-czf").arg(&arc).arg("-C").arg(&src).args(["docs", "note one.txt"]).status();
    assert!(st.unwrap().success());
    let packed = fs::read(&arc).unwrap();

    // The app launcher only notes what it was asked to open
    let opened = tmp.join("opened");
    let launcher = stub.join("xdg-open");
    fs::write(&launcher, format!("#!/bin/sh\nprintf %s \"$1\" > '{}'\n", opened.display())).unwrap();
    assert!(Command::new("chmod").arg("+x").arg(&launcher).status().unwrap().success());

    let _xvfb = spawn_xvfb(disp_n);
    let sock = rt.join("explorer_arc.sock");
    let mut daemon = ProcGuard(Some(
        Command::new("prlimit")
            .args(["--core=1:1", env!("CARGO_BIN_EXE_nfua-explorer-rs"), work.to_str().unwrap()])
            .env("PATH", format!("{}:{}", stub.display(), std::env::var("PATH").unwrap()))
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg_dir)
            .env("XDG_DATA_HOME", tmp.join("data"))
            .env("XDG_CACHE_HOME", tmp.join("cache"))
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_LOCALE", "en")
            .env("LANG", "C.UTF-8")
            .env("LC_ALL", "C.UTF-8")
            .env("NFUA_EXPLORER_SERVER", &sock)
            .env("NFUA_EXPLORER_FENCE", &tmp)
            .env("NFUA_HARNESS", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn explorer"),
    ));
    wait_pong(&sock);
    let j = wait_status(&sock, "start", |j| j["entries"] == 1);
    let win_id = j["windows"][0]["id"].as_u64().unwrap() as u32;
    let (conn, scr_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let root = conn.setup().roots[scr_num].root;
    let pkeys = PhysicalKeys::from_connection(&conn);
    let _ = conn.set_input_focus(InputFocus::PARENT, win_id, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(100));
    let key = |sym: u32| pkeys.code_for_keysym(sym).expect("keycode");
    let (down, ret, del, f2) = (key(0xff54), key(XK_RETURN), key(0xffff), key(XK_F2));
    let (ctrl, alt) = (key(XK_CONTROL_L), key(XK_ALT_L));
    let address = |p: &Path| p.display().to_string();
    let (at_root, at_docs) = (address(&arc), address(&arc.join("docs")));

    // 1. Enter opens the archive in place, and a folder in it
    xtest_key(&conn, down);
    xtest_key(&conn, ret);
    let j = wait_status(&sock, "enter the archive", |j| j["address"] == at_root.as_str() && j["entries"] == 2);
    assert_eq!((&j["location"], &j["tabs"]), (&"zip".into(), &1.into()));
    assert_eq!(j["windows"][0]["title"], "bundle.tar.gz");
    if let Some(shot) = std::env::var_os("NFUA_TEST_ARCHIVE_SHOT") {
        let _ = ipc::ask(&sock, &format!("SHOT {}", Path::new(&shot).display()), Duration::from_secs(2));
    }
    xtest_key(&conn, down);
    xtest_key(&conn, ret);
    wait_status(&sock, "enter docs", |j| j["address"] == at_docs.as_str() && j["entries"] == 1);

    // 2. Back, Forward, Up
    xtest_combo(&conn, &[alt], key(0xff51));
    wait_status(&sock, "back", |j| j["address"] == at_root.as_str());
    xtest_combo(&conn, &[alt], key(0xff53));
    wait_status(&sock, "forward", |j| j["address"] == at_docs.as_str());
    xtest_combo(&conn, &[alt], key(XK_UP));
    wait_status(&sock, "up", |j| j["address"] == at_root.as_str() && j["selection_count"] == 1);

    // 3. Delete, Shift+Delete, F2 and Ctrl+X change nothing and start no job
    xtest_key(&conn, down);
    xtest_key(&conn, del);
    xtest_combo(&conn, &[key(XK_SHIFT_L)], del);
    xtest_key(&conn, f2);
    xtest_combo(&conn, &[ctrl], key(b'x' as u32));
    let j = wait_status(&sock, "read-only", |j| j["entries"] == 2);
    assert_eq!(j["jobs"].as_array().unwrap().len(), 0);
    assert_eq!(fs::read(&arc).unwrap(), packed);

    // 4. Enter on a file hands a private copy to the app launcher
    xtest_key(&conn, ret);
    let t0 = Instant::now();
    while !opened.exists() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(30));
    }
    std::thread::sleep(Duration::from_millis(50));
    let file = PathBuf::from(fs::read_to_string(&opened).expect("nothing was opened"));
    assert!(file.starts_with(rt.join("nfua-explorer-archive-preview")), "{file:?}");
    assert_eq!(file.file_name().unwrap(), "note one.txt");
    assert_eq!(fs::read(&file).unwrap(), b"a note");

    // 5. Ctrl+A, Ctrl+C, then paste into a real folder
    xtest_combo(&conn, &[ctrl], key(b'a' as u32));
    xtest_combo(&conn, &[ctrl], key(b'c' as u32));
    wait_status(&sock, "copy", |j| j["selection_count"] == 2 && j["jobs"].as_array().unwrap().is_empty());
    std::thread::sleep(Duration::from_millis(150));
    let AskResult::Reply(r) = ipc::ask(&sock, &format!("PROPS:PASTE\t{}", dest.display()), Duration::from_secs(2)) else {
        panic!("PROPS:PASTE");
    };
    assert_eq!(r, "OK PASTE 2");
    wait_status(&sock, "paste", |j| j["jobs"].as_array().unwrap().is_empty());
    assert_eq!(fs::read(dest.join("docs/guide.md")).unwrap(), b"# guide");
    assert_eq!(fs::read(dest.join("note one.txt")).unwrap(), b"a note");

    // 6. A double click on the archive does the same as Enter
    let _ = ipc::ask(&sock, &format!("OPEN\t{}", work.display()), Duration::from_secs(2));
    wait_status(&sock, "outside again", |j| j["location"] == "dir" && j["entries"] == 1);
    std::thread::sleep(Duration::from_millis(500));
    let geom = conn.get_geometry(win_id).unwrap().reply().unwrap();
    let (x, y) = (geom.x + geom.width as i16 / 2 - 100, geom.y + ROW1_Y);
    xtest_click(&conn, root, x, y, 1);
    xtest_click(&conn, root, x, y, 1);
    wait_status(&sock, "double click", |j| j["address"] == at_root.as_str() && j["entries"] == 2);

    // 7. An address inside the archive can be opened directly
    let _ = ipc::ask(&sock, &format!("OPEN\t{at_docs}"), Duration::from_secs(2));
    wait_status(&sock, "address", |j| j["address"] == at_docs.as_str() && j["entries"] == 1);

    // 8. Live XTEST Spacebar Quick-Look open -> Arrow stepping -> Esc / Space close
    let _ = ipc::ask(&sock, &format!("OPEN\t{}", dest.display()), Duration::from_secs(2));
    wait_status(&sock, "dest open", |j| j["location"] == "dir" && j["entries"] == 2);
    let _ = conn.set_input_focus(InputFocus::PARENT, win_id, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(40));
    xtest_key(&conn, down);
    wait_status(&sock, "select first item", |j| j["selection_count"] == 1);
    let kc_space = key(0x0020);
    let kc_esc = key(0xff1b);
    xtest_key(&conn, kc_space);
    wait_status(&sock, "quick look open on Space", |j| j["quick_look_open"] == true);
    xtest_key(&conn, down);
    let j_ql = wait_status(&sock, "quick look arrow down", |j| j["quick_look_open"] == true && j["selection_count"] == 1);
    assert_eq!(j_ql["quick_look_open"], true);
    xtest_key(&conn, kc_esc);
    wait_status(&sock, "quick look closed on Esc", |j| j["quick_look_open"] == false);
    xtest_key(&conn, kc_space);
    wait_status(&sock, "quick look reopened on Space", |j| j["quick_look_open"] == true);
    xtest_key(&conn, kc_space);
    wait_status(&sock, "quick look toggled off on Space", |j| j["quick_look_open"] == false);

    let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
    if let Some(mut c) = daemon.0.take() {
        let _ = c.wait();
    }
}

/// Middle of the first row in Details view at 200 %.
const ROW1_Y: i16 = 250;
