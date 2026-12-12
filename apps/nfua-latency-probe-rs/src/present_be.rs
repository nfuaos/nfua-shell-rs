//! Backend A (Mesa / modesetting): `PresentPixmap` of three server-side pixmaps.
//!
//! * Seeded with `PresentNotifyMSC(win, serial, 0, 1, 0)`; `msc == 0` means no hardware VBlank
//!   and the proof does not run.
//! * Per frame `τ = msc_prev + 1`: the scene's rectangles are filled into an idle pixmap
//!   (`PolyFillRectangle`, drawn by the GPU), then `PresentPixmap(…, target_msc = τ, divisor 0)`
//!   with options `NONE` (never `ASYNC` / `COPY`, so the server is free to flip). A pixmap is
//!   reused only after its `IdleNotify`.
//! * Late latch (default): the frame is drawn and submitted at `ust_prev + T − margin`, the
//!   pointer sampled just before drawing. `margin` covers the measured wake + draw cost.
//! * A completion that never comes, a resize, an unmap (minimize) or a fully obscured window
//!   ends the proof as **incomplete** ([`proof::Abort`]). A pixmap the server was handed stays
//!   busy until its `IdleNotify` or the teardown that frees it: it is never drawn into while
//!   the server may still read it. The next proof starts with new pixmaps, a new seed and new
//!   timing.

use nfua_common_rs::display_hz::MeasuredPeriod;
use x11rb::connection::Connection;
use x11rb::protocol::present::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ChangeGCAux, ConnectionExt as _, Rectangle};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::hist::FixedHist;
use crate::input_thread::mono_ns;
use crate::proof::{self, Abort, BackendKind, EndReason, ProofConfig, ProofOutcome, TightTimerSlack, Warning};
use crate::scene::{self, Rgb, SceneOpts};
use crate::vblank::{Completion, Mode, VblankStats};

const PIXMAPS: usize = 3;
/// On-time frames the late latch needs before the proof counts (calibration).
const CALIBRATE_FRAMES: u32 = 60;
/// Longest calibration.
const CALIBRATE_MAX_NS: u64 = 3_000_000_000;
/// Present is the Mesa path; `gsync` is only asked on the GLX path.
const BACKEND_IS_NVIDIA: bool = false;

/// Present version, `None` without the extension.
pub fn present_version(conn: &RustConnection) -> Option<(u32, u32)> {
    let r = conn.present_query_version(1, 2).ok()?.reply().ok()?;
    Some((r.major_version, r.minor_version))
}

/// What the seed `NotifyMSC` returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seed {
    pub msc: u64,
    pub ust_ns: u64,
}

fn pixel_of(c: Rgb, depth: u8) -> u32 {
    let (r, g, b) = (u32::from(c.0), u32::from(c.1), u32::from(c.2));
    if depth >= 24 {
        (r << 16) | (g << 8) | b
    } else {
        ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3)
    }
}

fn mode_of(m: present::CompleteMode) -> Mode {
    match m {
        present::CompleteMode::FLIP => Mode::Flip,
        present::CompleteMode::SKIP => Mode::Skip,
        present::CompleteMode::SUBOPTIMAL_COPY => Mode::SuboptimalCopy,
        _ => Mode::Copy,
    }
}

/// Fill the scene into `pix`, batching rectangles of one colour.
fn draw(conn: &RustConnection, pix: u32, gc: u32, depth: u8, rects: &[(scene::Rect, Rgb)]) -> Result<(), String> {
    let mut i = 0;
    let mut batch: Vec<Rectangle> = Vec::with_capacity(64);
    while i < rects.len() {
        let colour = rects[i].1;
        batch.clear();
        while i < rects.len() && rects[i].1 == colour {
            let r = rects[i].0;
            batch.push(Rectangle { x: r.x as i16, y: r.y as i16, width: r.w as u16, height: r.h as u16 });
            i += 1;
        }
        conn.change_gc(gc, &ChangeGCAux::new().foreground(pixel_of(colour, depth))).map_err(|e| e.to_string())?;
        conn.poly_fill_rectangle(pix, gc, &batch).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The GC and pixmaps of one run, freed on drop (before the window guard destroys the window).
struct Drawables<'c> {
    conn: &'c RustConnection,
    gc: Option<u32>,
    pix: Vec<u32>,
}

impl Drop for Drawables<'_> {
    fn drop(&mut self) {
        for &p in &self.pix {
            let _ = self.conn.free_pixmap(p);
        }
        if let Some(gc) = self.gc {
            let _ = self.conn.free_gc(gc);
        }
        let _ = self.conn.flush();
    }
}

/// Seed the MSC and wait for its answer (or 500 ms).
pub fn seed(conn: &RustConnection, win: u32, serial: u32) -> Result<Option<Seed>, String> {
    conn.present_notify_msc(win, serial, 0, 1, 0).map_err(|e| e.to_string())?;
    conn.flush().map_err(|e| e.to_string())?;
    let deadline = mono_ns() + 500_000_000;
    while let Some(ev) = proof::wait_event(conn, Some(deadline))? {
        if let Event::PresentCompleteNotify(c) = ev {
            if c.window == win && c.serial == serial && c.kind == present::CompleteKind::NOTIFY_MSC {
                return Ok(Some(Seed { msc: c.msc, ust_ns: c.ust.saturating_mul(1000) }));
            }
        }
    }
    Ok(None)
}

/// Run the proof. `progress` gets the stats about 4 times a second.
pub fn run(
    conn: &RustConnection,
    screen: usize,
    cfg: &ProofConfig,
    mut progress: impl FnMut(&VblankStats),
) -> Result<ProofOutcome, String> {
    let crtcs = proof::crtc_list(conn, screen);
    let crtc = proof::pick_crtc(&crtcs, cfg.monitor).ok_or("no active monitor")?;
    let randr = (crtc.period_ns > 0).then_some(crtc.period_ns);
    let mut warnings = proof::preflight_warnings(conn, screen, BACKEND_IS_NVIDIA);
    let out = |mut stats: VblankStats, ended, warnings, measured: &MeasuredPeriod, wall| ProofOutcome {
        backend: BackendKind::Present,
        stats: {
            stats.finish_period(measured.period_ns());
            stats
        },
        randr_period_ns: randr,
        measured_period_ns: measured.period_ns(),
        crtc,
        ended,
        warnings,
        wall_ns: wall,
    };
    let mut measured = MeasuredPeriod::default();
    if present_version(conn).is_none() {
        warnings.push(Warning::NoVblank);
        return Ok(out(VblankStats::new(crtc.period_ns), EndReason::NoVblank, warnings, &measured, 0));
    }
    // Guards drop in reverse: timer slack, pixmaps + GC, then the window (cursor shown again).
    let mut pw = proof::create_proof_window(conn, screen, &crtc, None)?;
    let win = pw.win;
    let depth = conn.setup().roots[screen].root_depth;
    let eid = conn.generate_id().map_err(|e| e.to_string())?;
    conn.present_select_input(eid, win, present::EventMask::COMPLETE_NOTIFY | present::EventMask::IDLE_NOTIFY)
        .map_err(|e| e.to_string())?;
    let mut res = Drawables { conn, gc: None, pix: Vec::with_capacity(PIXMAPS) };
    let gc = conn.generate_id().map_err(|e| e.to_string())?;
    conn.create_gc(gc, win, &x11rb::protocol::xproto::CreateGCAux::new().graphics_exposures(0))
        .map_err(|e| e.to_string())?;
    res.gc = Some(gc);
    let mut pix = [0u32; PIXMAPS];
    for p in &mut pix {
        *p = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_pixmap(depth, *p, win, crtc.w as u16, crtc.h as u16).map_err(|e| e.to_string())?;
        res.pix.push(*p);
    }
    let mut busy = [false; PIXMAPS];
    conn.map_window(win).map_err(|e| e.to_string())?;
    if cfg.hide_cursor {
        pw.hide_cursor();
    }
    conn.flush().map_err(|e| e.to_string())?;

    // Wait for the map so the first frames are not thrown away.
    let map_deadline = mono_ns() + 1_000_000_000;
    while let Some(ev) = proof::wait_event(conn, Some(map_deadline))? {
        if matches!(ev, Event::MapNotify(_) | Event::Expose(_)) {
            break;
        }
    }
    let mut serial: u32 = 1;
    let Some(sd) = seed(conn, win, serial)? else {
        warnings.push(Warning::NoVblank);
        return Ok(out(VblankStats::new(crtc.period_ns), EndReason::NoVblank, warnings, &measured, 0));
    };
    if sd.msc == 0 {
        warnings.push(Warning::NoVblank);
        let mut s = VblankStats::new(crtc.period_ns);
        s.zero_msc = true;
        return Ok(out(s, EndReason::NoVblank, warnings, &measured, 0));
    }
    let slack = TightTimerSlack::on();
    let mut stats = VblankStats::new(crtc.period_ns);
    let mut cost = FixedHist::new();
    let opts_base = {
        let mut o = SceneOpts::new(crtc.w as i32, crtc.h as i32, cfg.scale);
        o.sweep = cfg.sweep;
        if let Some(s) = cfg.step {
            o.step = s.max(1);
        }
        o
    };
    let t0 = mono_ns();
    let end_at = cfg.seconds.map(|s| t0 + (s.max(0.0) * 1e9) as u64);
    let (mut msc_prev, mut ust_prev) = (sd.msc, sd.ust_ns);
    let mut frame = 0u64;
    let mut last_progress = 0u64;
    let mut ended = EndReason::Done;
    let mut in_flight: Option<(u32, u64, u64)> = None; // (serial, target, submit)
    // Since when every pixmap has been busy.
    let mut starved: Option<u64> = None;
    // Late latch: a frame that missed its VBlank raises the margin by 1 ms (up to T/2). The first
    // frames calibrate it and are not counted; calibration ends after 60 on-time frames in a row.
    let mut margin_floor = 0u64;
    // A server without CRTC timings (virtual) has no hardware VBlank time to latch against.
    let latch = cfg.latch && crtc.period_ns > 0;
    let mut calibrating = if latch { CALIBRATE_FRAMES } else { 0 };
    'outer: loop {
        if end_at.is_some_and(|e| mono_ns() >= e) {
            break;
        }
        // RandR period, or the measured one on servers without CRTC timings.
        let period = stats.period_ns;
        // 1. Late latch: sleep until ust_prev + T − margin, still handling events.
        if in_flight.is_none() {
            let margin = (cost.percentile(0.99).unwrap_or(0) * 1000 + 300_000)
                .max(margin_floor)
                .clamp(500_000, (period / 2).max(500_000));
            let wake = if latch && ust_prev > 0 && period > 0 { ust_prev + period.saturating_sub(margin) } else { 0 };
            while mono_ns() < wake {
                if let Some(ev) = proof::wait_event(conn, Some(wake))? {
                    if let Some(why) = handle_misc(conn, &ev, win, &crtc, &pix, &mut busy) {
                        ended = why;
                        break 'outer;
                    }
                }
            }
            // 2. Draw into an idle pixmap.
            let woke = mono_ns();
            let Some(slot) = busy.iter().position(|b| !b) else {
                // All three still on screen / queued: wait for an IdleNotify, but not forever.
                let since = *starved.get_or_insert(woke);
                if woke.saturating_sub(since) >= completion_timeout(period) {
                    ended = EndReason::Aborted(Abort::Timeout);
                    break;
                }
                if let Some(ev) = proof::wait_event(conn, Some(woke + 100_000_000))? {
                    if let Some(why) = handle_misc(conn, &ev, win, &crtc, &pix, &mut busy) {
                        ended = why;
                        break;
                    }
                }
                continue;
            };
            starved = None;
            let tau = msc_prev + 1;
            let mut opts = opts_base;
            opts.pointer = conn
                .query_pointer(win)
                .ok()
                .and_then(|c| c.reply().ok())
                .filter(|p| p.same_screen)
                .map(|p| (i32::from(p.win_x), i32::from(p.win_y)));
            frame += 1;
            let rects = scene::scene(tau, &opts, &proof::stats_line(frame, &stats));
            draw(conn, pix[slot], gc, depth, &rects)?;
            serial = serial.wrapping_add(1);
            conn.present_pixmap(
                win,
                pix[slot],
                serial,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                present::Option::NONE.into(),
                tau,
                0,
                0,
                &[],
            )
            .map_err(|e| e.to_string())?;
            conn.flush().map_err(|e| e.to_string())?;
            let submit = mono_ns();
            if wake > 0 {
                cost.record(submit.saturating_sub(wake) / 1000);
            }
            busy[slot] = true;
            in_flight = Some((serial, tau, submit));
        }
        // 3. Wait for the completion (bounded so a stuck server cannot hang the proof).
        let Some(ev) = proof::wait_event(conn, Some(mono_ns() + completion_timeout(period)))? else {
            // No answer: the server may still own every pixmap it was handed, and the MSC the
            // next frame would target is unknown. Nothing after this is measurable: the proof
            // ends here as incomplete (the pixmaps are freed with the window, never redrawn).
            ended = EndReason::Aborted(Abort::Timeout);
            break;
        };
        if let Some(why) = handle_misc(conn, &ev, win, &crtc, &pix, &mut busy) {
            ended = why;
            break;
        }
        if let Event::PresentCompleteNotify(c) = &ev {
            if c.window == win && c.kind == present::CompleteKind::PIXMAP {
                if let Some((s, tau, submit)) = in_flight {
                    if s == c.serial {
                        let ust = c.ust.saturating_mul(1000);
                        let late = c.msc > tau || c.mode == present::CompleteMode::SKIP;
                        if late && latch {
                            margin_floor = (margin_floor.max(500_000) + 1_000_000).min(stats.period_ns / 2);
                        }
                        stats.on_complete(Completion { target_msc: tau, msc: c.msc, ust_ns: ust, submit_ns: submit, mode: mode_of(c.mode) });
                        if calibrating > 0 {
                            calibrating = if late { CALIBRATE_FRAMES } else { calibrating - 1 };
                            if calibrating == 0 || mono_ns().saturating_sub(t0) >= CALIBRATE_MAX_NS {
                                calibrating = 0;
                                stats = VblankStats::new(stats.period_ns);
                            }
                        }
                        if c.mode != present::CompleteMode::SKIP {
                            msc_prev = c.msc;
                            ust_prev = ust;
                            measured.note(ust, c.msc);
                            if stats.period_ns == 0 {
                                if let Some(p) = measured.period_ns() {
                                    stats.set_period(p);
                                }
                            }
                        }
                        in_flight = None;
                    }
                }
            }
        }
        let now = mono_ns();
        if now.saturating_sub(last_progress) >= 250_000_000 {
            last_progress = now;
            progress(&stats);
        }
    }
    let wall = mono_ns().saturating_sub(t0);
    drop(slack);
    drop(res);
    drop(pw);
    if stats.flips == 0 && stats.copies > 0 {
        warnings.push(Warning::NeverFlipped);
    }
    progress(&stats);
    Ok(out(stats, ended, warnings, &measured, wall))
}

/// How long a frame's completion (or a pixmap's release) may take: four periods + 100 ms.
fn completion_timeout(period_ns: u64) -> u64 {
    4 * period_ns.max(1_000_000) + 100_000_000
}

/// Idle pixmaps, Esc, window close and display changes. `Some(reason)` = stop.
fn handle_misc(conn: &RustConnection, ev: &Event, win: u32, crtc: &nfua_common_rs::display_hz::CrtcRate, pix: &[u32; PIXMAPS], busy: &mut [bool; PIXMAPS]) -> Option<EndReason> {
    if let Some(why) = proof::display_change(ev, win, crtc.w, crtc.h) {
        return Some(why);
    }
    match ev {
        Event::PresentIdleNotify(i) if i.window == win => {
            // The only way a pixmap becomes free again while the proof runs.
            if let Some(k) = pix.iter().position(|&p| p == i.pixmap) {
                busy[k] = false;
            }
            None
        }
        Event::KeyPress(_) if proof::is_escape(conn, ev) => Some(EndReason::Escape),
        Event::DestroyNotify(d) if d.window == win => Some(EndReason::Closed),
        Event::ClientMessage(_) => Some(EndReason::Closed),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixels_for_24_and_16_bit() {
        assert_eq!(pixel_of((0x38, 0xbd, 0xf8), 24), 0x38bdf8);
        assert_eq!(pixel_of((255, 255, 255), 16), 0xffff);
        assert_eq!(pixel_of((0, 0, 0), 16), 0);
        assert_eq!(mode_of(present::CompleteMode::FLIP), Mode::Flip);
        assert_eq!(mode_of(present::CompleteMode::COPY), Mode::Copy);
    }
}
