//! `--screenshot-steps DIR`: every page rendered offscreen into lossless PNGs, from a saved
//! probe and a real dry run of the engine (no root, no disk writes).

use super::pages::{self, WIN_H, WIN_W};
use super::paint::{Painter, Palette};
use super::state::*;
use super::{display, WizardOptions};
use crate::plan::MonitorMode;
use crate::runner::{self, ProgressEvent, RunOptions};
use nfua_common_rs::shm_surface::{self, ShmSurface};
use nfua_common_rs::text::TextEngine;
use std::path::Path;
use std::time::Duration;
use x11rb::connection::Connection;

fn shoot(text: &mut TextEngine, w: &Wizard, s: f32, pointer: Option<(f32, f32)>, file: &Path) -> Result<(), String> {
    let (pw, ph) = ((WIN_W as f32 * s).round() as u32, (WIN_H as f32 * s).round() as u32);
    let mut surf = ShmSurface::new_offscreen(pw, ph);
    let pal = Palette::new(w.light);
    surf.clear(pal.bg);
    let mut p = Painter { surf: &mut surf, text, s, pal, modern: w.modern, pointer, pressed: None, clip_y: None };
    pages::render(w, &mut p);
    surf.save_png(file).map_err(|e| format!("{}: {e}", file.display()))?;
    println!("{}", file.display());
    Ok(())
}

/// Every event of a dry run of `w`'s plan.
fn dry_events(w: &Wizard) -> Result<Vec<ProgressEvent>, String> {
    let plan = w.build_plan().ok_or("no plan")?;
    let (tx, rx) = std::sync::mpsc::channel();
    let opts = RunOptions { dry_run: true, dry_step_delay: Duration::ZERO, ..RunOptions::default() };
    runner::run_install_with(&plan, &w.probe, &opts, tx)?;
    Ok(rx.into_iter().collect())
}

pub fn capture(opts: &WizardOptions, dir: &Path) -> Result<i32, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let x = x11rb::rust_connection::RustConnection::connect(None).ok();
    let (scale, monitors) = match &x {
        Some((c, n)) => {
            let root = c.setup().roots[*n].root;
            (shm_surface::detect_scale_strict(Some(c), *n), display::detect_monitors(c, root))
        }
        None => (shm_surface::detect_scale_strict(None, 0), Vec::new()),
    };
    let probe = match &opts.probe {
        Some(p) => p.clone(),
        None => crate::probe::probe_system()?,
    };
    let monitors = if monitors.is_empty() {
        probe.screen_res.map(|(w, h)| vec![MonitorMode { output: "Screen".into(), w, h, rate: 60.0, x: 0, y: 0, primary: true, mm_w: 0, mm_h: 0 }]).unwrap_or_default()
    } else {
        monitors
    };
    let mut text = TextEngine::new(None).ok_or("no fonts: the text engine could not start")?;
    let s = scale.max(0.5);
    let mut w = Wizard::new(probe, true, monitors, f64::from(s));
    let f = |n: &str| dir.join(n);
    // 1 welcome (+ the light / modern look and the open language list)
    shoot(&mut text, &w, s, None, &f("step1_welcome.png"))?;
    let mut v = w.clone();
    v.light = true;
    v.modern = true;
    shoot(&mut text, &v, s, None, &f("step1_welcome_light_modern.png"))?;
    let mut v = w.clone();
    v.set_locale("uk");
    shoot(&mut text, &v, s, None, &f("step1_language_list.png"))?;
    // 2 region: Ukrainian, typing test
    w.set_locale("uk_UA.UTF-8");
    w.next();
    w.focus = Some(Field::TestTyping);
    for ch in "Привіт, NFUA!".chars() {
        w.edit(Field::TestTyping, |t| t.insert(ch));
    }
    shoot(&mut text, &w, s, None, &f("step2_region.png"))?;
    w.focus = None;
    // 3 disk: erase, erase + luks2, shrink/dual-boot, replace and manual
    w.next();
    shoot(&mut text, &w, s, None, &f("step3_disk.png"))?;
    let mut v = w.clone();
    v.set_mode(DiskMode::Erase);
    v.toggle_luks2();
    v.edit(Field::LuksPassphrase, |t| t.set("Nfua!Luks#2026"));
    v.edit(Field::LuksConfirm, |t| t.set("Nfua!Luks#2026"));
    shoot(&mut text, &v, s, None, &f("step3_disk_luks.png"))?;
    let mut v = w.clone();
    v.set_mode(DiskMode::Shrink);
    shoot(&mut text, &v, s, None, &f("step3_disk_shrink_luks.png"))?;
    let mut v = w.clone();
    v.set_mode(DiskMode::Replace);
    shoot(&mut text, &v, s, None, &f("step3_disk_replace.png"))?;
    let mut v = w.clone();
    v.set_mode(DiskMode::Manual);
    shoot(&mut text, &v, s, None, &f("step3_disk_manual.png"))?;
    // 4 account
    w.next();
    for ch in "Anna Smith".chars() {
        w.edit(Field::FullName, |t| t.insert(ch));
    }
    w.edit(Field::Password, |t| t.set("secret pass"));
    w.edit(Field::Confirm, |t| t.set("secret pass"));
    w.focus = Some(Field::Confirm);
    shoot(&mut text, &w, s, None, &f("step4_account.png"))?;
    // 5 review
    if !w.next() {
        return Err(format!("the account page did not allow Next: {:?}", w.blocker(STEP_ACCOUNT)));
    }
    w.confirm_erase = true;
    shoot(&mut text, &w, s, None, &f("step5_review.png"))?;
    let mut v = w.clone();
    v.probe.squashfs_path = None;
    v.edit(Field::Username, |t| t.set("root"));
    shoot(&mut text, &v, s, None, &f("step5_review_blocked.png"))?;
    // 6 installing / done, from a real dry run of the engine
    let events = dry_events(&w)?;
    w.start_install().ok_or("the review did not allow the install")?;
    let mut done = w.clone();
    let mut failed = w.clone();
    for ev in events.iter().take_while(|e| e.percent < 46.0) {
        w.apply_event(ev);
    }
    shoot(&mut text, &w, s, None, &f("step6_installing.png"))?;
    for ev in &events {
        done.apply_event(ev);
    }
    shoot(&mut text, &done, s, None, &f("step6_done.png"))?;
    // the failure page (a simulated error at the formatting step)
    for ev in events.iter().take_while(|e| e.step_idx < 2) {
        failed.apply_event(ev);
    }
    failed.apply_event(&ProgressEvent {
        step_idx: 2,
        step_count: runner::STAGES.len(),
        stage: runner::STAGES[2].0.into(),
        detail: "mkfs.btrfs -f -L 'NFUA OS' /dev/nvme0n1p2 failed (exit status: 1): ERROR: unable to open /dev/nvme0n1p2: Device or resource busy".into(),
        percent: 3.0,
        speed_mbs: None,
        eta_secs: None,
        done: true,
        error: Some("mkfs.btrfs -f -L 'NFUA OS' /dev/nvme0n1p2 failed (exit status: 1): ERROR: unable to open /dev/nvme0n1p2: Device or resource busy".into()),
    });
    shoot(&mut text, &failed, s, None, &f("step6_failed.png"))?;
    Ok(0)
}
