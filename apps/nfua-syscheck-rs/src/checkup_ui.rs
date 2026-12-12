//! Full PC Checkup tab: one Run button, live step progress, and the "What's good · What's off ·
//! Where to look" scorecard. A child module of `ui`; it paints with the Stress tab's `Ctx`.

use super::stress_ui::Ctx;
use super::*;
use crate::checkup::{self, CheckResult, CheckupOptions, Event, Jump, Overall, Report, Status, STEP_COUNT};
use std::thread::JoinHandle;

/// What a released control asks the event loop to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckupAction {
    None,
    Start,
    Open(Jump),
}

pub(super) struct CheckupUi {
    pub quick: bool,
    pub sandbox: bool,
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    /// Step being run (0-based) and its live line / progress.
    pub step: Option<usize>,
    pub live: String,
    pub frac: f32,
    /// Results that came in so far (step order).
    pub done: Vec<CheckResult>,
    pub report: Option<Report>,
    pub message: Option<String>,
    /// Control under the pointer at ButtonPress; fires only if released on it.
    pub pressed: Option<HitId>,
    started: Option<Instant>,
}

impl CheckupUi {
    pub fn new(sandbox: bool) -> Self {
        Self {
            quick: false,
            sandbox,
            cancel: Arc::new(AtomicBool::new(false)),
            worker: None,
            step: None,
            live: String::new(),
            frac: 0.0,
            done: Vec::new(),
            report: None,
            message: None,
            pressed: None,
            started: None,
        }
    }

    pub fn running(&self) -> bool {
        self.worker.is_some()
    }

    pub fn options(&self) -> CheckupOptions {
        let mut o = CheckupOptions::new(self.quick);
        o.sandbox = o.sandbox || self.sandbox;
        o
    }

    fn reset_for_run(&mut self) {
        self.cancel = Arc::new(AtomicBool::new(false));
        self.step = None;
        self.live.clear();
        self.frac = 0.0;
        self.done.clear();
        self.report = None;
        self.message = None;
        self.started = Some(Instant::now());
    }

    /// Start the seven checks on a worker thread; events arrive as `WorkerMsg::Checkup*`.
    pub fn start(&mut self, tx: &mpsc::Sender<WorkerMsg>, wake_fd: libc::c_int) {
        if self.running() {
            return;
        }
        self.reset_for_run();
        let opts = self.options();
        let cancel = self.cancel.clone();
        let tx = tx.clone();
        let spawned = std::thread::Builder::new()
            .name("full-checkup".into())
            .spawn(move || {
                let emit = |e: Event| {
                    let _ = tx.send(WorkerMsg::Checkup(e));
                    wake_pipe(wake_fd);
                };
                let report = checkup::run(&opts, &cancel, &emit);
                let _ = tx.send(WorkerMsg::CheckupDone(Box::new(report)));
                wake_pipe(wake_fd);
            });
        match spawned {
            Ok(h) => self.worker = Some(h),
            Err(e) => self.message = Some(format!("Could not start the checkup: {e}")),
        }
    }

    /// Run synchronously on this thread (screenshot mode).
    pub fn run_blocking(&mut self) {
        self.reset_for_run();
        let opts = self.options();
        let report = checkup::run(&opts, &self.cancel, &|_| {});
        self.done = report.results.clone();
        self.report = Some(report);
    }

    pub fn request_stop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn on_event(&mut self, e: Event) {
        match e {
            Event::Step { index } => {
                self.step = Some(index);
                self.live.clear();
                self.frac = 0.0;
            }
            Event::Live { index, detail, frac } => {
                if self.step == Some(index) {
                    self.live = detail;
                    self.frac = frac;
                }
            }
            Event::Done(r) => {
                self.frac = 1.0;
                self.done.push(r);
            }
        }
    }

    pub fn on_finished(&mut self, report: Report) {
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        self.step = None;
        self.done = report.results.clone();
        self.report = Some(report);
    }

    /// Cancel and join (window closing).
    pub fn shutdown(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }

    pub fn nav_severity(&self) -> CheckSeverity {
        match self.report.as_ref().map(|r| r.overall) {
            Some(Overall::Critical) => CheckSeverity::Fail,
            Some(Overall::Attention) => CheckSeverity::Warn,
            Some(Overall::AllClear) => CheckSeverity::Pass,
            _ => CheckSeverity::Info,
        }
    }

    /// Rows in scorecard order (issues, warnings, passes, skipped).
    pub fn rows(&self) -> Vec<CheckResult> {
        let mut v = self.done.clone();
        checkup::scorecard_order(&mut v);
        v
    }

    pub fn click(&mut self, id: HitId) -> CheckupAction {
        let running = self.running();
        match id {
            HitId::CheckupRun => {
                if running {
                    self.request_stop();
                    CheckupAction::None
                } else {
                    CheckupAction::Start
                }
            }
            HitId::CheckupMode(q) if !running => {
                self.quick = q;
                CheckupAction::None
            }
            HitId::CheckupOpen(i) => self.rows().get(i).map_or(CheckupAction::None, |r| CheckupAction::Open(r.jump)),
            _ => CheckupAction::None,
        }
    }
}

pub(super) fn is_mouseup_hit(id: HitId) -> bool {
    matches!(id, HitId::CheckupRun | HitId::CheckupMode(_) | HitId::CheckupOpen(_))
}

/// Launch `nfua-settings` with the given arguments, detached; the child is reaped off-thread.
pub(super) fn open_settings(args: &[&str]) -> Result<(), String> {
    let mut child = Command::new("nfua-settings")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Could not open Settings ({e})."))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

fn status_colors(pal: &Palette, s: Status) -> (Rgb, Rgb, Rgb) {
    match s {
        Status::Pass => (pal.good_bg, pal.good_border, pal.good_fg),
        Status::Warn => (pal.warn_bg, pal.warn_border, pal.warn_fg),
        Status::Fail => (pal.tok.danger, pal.tok.danger, (255, 255, 255)),
        Status::Skip => (pal.tok.card2, pal.tok.border, pal.tok.muted),
    }
}

fn edge_color(pal: &Palette, s: Status) -> Rgb {
    match s {
        Status::Pass => pal.tok.success,
        Status::Warn => pal.tok.warning,
        Status::Fail => pal.tok.danger,
        Status::Skip => pal.tok.border_strong,
    }
}

/// Filled or outlined button; returns its width.
#[allow(clippy::too_many_arguments)]
fn button(c: &mut Ctx, id: HitId, label: &str, x: i32, y: i32, h: i32, size: f32, kind: BtnKind, min_w: i32) -> i32 {
    let pal = *c.pal;
    let tw = c.text_w(label, size, FontRole::UiBold);
    let w = (tw + c.s(36)).max(min_w);
    let hov = c.hover == Some(id) || c.pressed == Some(id);
    let (bg, border, fg) = match kind {
        BtnKind::Primary => (if hov { pal.accent_hover } else { pal.tok.accent }, None, pal.tok.accent_ink),
        BtnKind::Danger => (
            if hov { mix_rgb(pal.tok.danger, (0, 0, 0), 0.14) } else { pal.tok.danger },
            None,
            (255, 255, 255),
        ),
        BtnKind::Secondary => (
            if hov { pal.tok.hover } else { pal.tok.card },
            Some(if hov { pal.tok.accent } else { pal.tok.border_strong }),
            if hov { pal.tok.accent } else { pal.tok.text },
        ),
    };
    c.rrect(x, y, w, h, pal.tok.r_pill, bg, border);
    c.label_mid(x + (w - tw) / 2, y, h, x + w, label, size, FontRole::UiBold, fg);
    c.hit(id, x, y, w, h, true);
    w
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_checkup_tab(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    hits: &mut Vec<HitZone>,
    hover: Option<HitId>,
    st: &CheckupUi,
    x: i32,
    y: i32,
    w: i32,
    vp0: i32,
    vp1: i32,
) -> i32 {
    let mut c = Ctx {
        surf,
        text,
        pal,
        scale,
        hits,
        hover,
        pressed: st.pressed,
        vp0,
        vp1,
        draw: true,
    };
    let gap = c.s(12);
    let h1 = c.card(x, y, w, |c, ix, iy, iw| controls(c, st, ix, iy, iw));
    if st.done.is_empty() && st.report.is_none() {
        return h1;
    }
    let h2 = c.card(x, y + h1 + gap, w, |c, ix, iy, iw| scorecard(c, st, ix, iy, iw));
    h1 + gap + h2
}

fn controls(c: &mut Ctx, st: &CheckupUi, x: i32, y0: i32, w: i32) -> i32 {
    let pal = *c.pal;
    let running = st.running();
    let mut y = y0;
    y += c.wrapped(
        x,
        y,
        w,
        crate::i18n::tr("1-Click Full PC Checkup"),
        14.0,
        FontRole::UiBold,
        pal.tok.text,
    );
    y += c.s(2);
    y += c.wrapped(
        x,
        y,
        w,
        crate::i18n::tr("Seven checks in one go: monitor link, USB polling, mouse flatness, CPU / RAM / GPU stress, then storage health, network jitter and anti-cheat readiness. Problems are listed first, each with where to look."),
        11.5,
        FontRole::UiRegular,
        pal.tok.muted,
    );
    y += c.s(12);

    // Mode pills (label expands dynamically and pills wrap onto second row if narrow).
    let ph = c.s(28);
    let pgap = c.s(8);
    let burn_lbl = crate::i18n::tr("Burn length");
    let label_w = (c.text_w(burn_lbl, 11.5, FontRole::UiBold) + c.s(14)).max(c.s(92));
    c.label_mid(x, y, ph, x + label_w, burn_lbl, 11.5, FontRole::UiBold, pal.tok.muted);
    let norm_lbl = crate::i18n::tr("Normal · 10 s per burn");
    let quick_lbl = crate::i18n::tr("Quick · 3 s per burn");
    let mut px = x + label_w;
    let mut py = y;
    let norm_pw = c.text_w(norm_lbl, 12.0, if !st.quick { FontRole::UiBold } else { FontRole::UiRegular }) + c.s(26);
    if px + norm_pw > x + w && px > x + label_w {
        px = x + label_w;
        py += ph + pgap;
    }
    px += c.pill(HitId::CheckupMode(false), norm_lbl, px, py, ph, !st.quick, !running) + pgap;
    let quick_pw = c.text_w(quick_lbl, 12.0, if st.quick { FontRole::UiBold } else { FontRole::UiRegular }) + c.s(26);
    if px + quick_pw > x + w && px > x + label_w {
        px = x + label_w;
        py += ph + pgap;
    }
    c.pill(HitId::CheckupMode(true), quick_lbl, px, py, ph, st.quick, !running);
    y = py + ph + c.s(16);

    // Primary action + wrapped hints.
    let bh = c.s(44);
    let (label, kind) = if running {
        (crate::i18n::tr("STOP"), BtnKind::Danger)
    } else {
        (crate::i18n::tr("Run 1-Click Full PC Checkup"), BtnKind::Primary)
    };
    let bw = button(c, HitId::CheckupRun, label, x, y, bh, 14.0, kind, c.s(260));
    let hint_x = x + bw + c.s(16);
    let avail_hint = x + w - hint_x;
    let opts = st.options();
    let line1 = crate::i18n::checkup_about_total(opts.burn().as_secs() * 3 + 4);
    let line2 = if running {
        crate::i18n::tr("Esc or STOP ends the checkup at once.")
    } else {
        crate::i18n::tr("Leaving this tab or closing the window stops a running checkup.")
    };
    if avail_hint >= c.s(220) {
        let was = c.draw;
        c.draw = false;
        let h1 = c.wrapped(hint_x, 0, avail_hint, &line1, 11.5, FontRole::UiBold, pal.tok.text);
        let h2 = c.wrapped(hint_x, 0, avail_hint, line2, 11.5, FontRole::UiRegular, pal.tok.muted);
        c.draw = was;
        let hints_h = h1 + h2;
        let hy = y + ((bh - hints_h) / 2).max(0);
        c.wrapped(hint_x, hy, avail_hint, &line1, 11.5, FontRole::UiBold, pal.tok.text);
        c.wrapped(hint_x, hy + h1, avail_hint, line2, 11.5, FontRole::UiRegular, pal.tok.muted);
        y += bh.max(hints_h) + c.s(14);
    } else {
        y += bh + c.s(8);
        y += c.wrapped(x, y, w, &line1, 11.5, FontRole::UiBold, pal.tok.text);
        y += c.wrapped(x, y, w, line2, 11.5, FontRole::UiRegular, pal.tok.muted) + c.s(14);
    }

    // Step tracker: seven chips (7 or 4 columns depending on widest chip text).
    let cg = c.s(6);
    let chip_h = c.s(30);
    let mut tags = Vec::with_capacity(STEP_COUNT);
    let mut max_tag_w = 0i32;
    for (i, def) in checkup::STEPS.iter().enumerate() {
        let res = st.done.iter().find(|r| r.step == i + 1);
        let current = running && st.step == Some(i) && res.is_none();
        let tag = match res {
            Some(r) => format!("{} {}", i + 1, crate::i18n::checkup_chip_status_tr(r.status)),
            None if current => format!("{} {}", i + 1, crate::i18n::tr("RUNNING")),
            None => format!("{} {}", i + 1, crate::i18n::checkup_short_chip_tr(def.id)),
        };
        max_tag_w = max_tag_w.max(c.text_w(&tag, 10.5, FontRole::UiBold));
        tags.push((tag, res.map(|r| r.status), current));
    }
    let min_chip_w = (max_tag_w + c.s(14)).max(c.s(96));
    let cols = if (w - cg * 6) / 7 >= min_chip_w { 7 } else { 4 };
    let chip_w = (w - cg * (cols - 1)) / cols;
    for (i, (tag, status_opt, current)) in tags.iter().enumerate() {
        let cx = x + (i as i32 % cols) * (chip_w + cg);
        let cy = y + (i as i32 / cols) * (chip_h + cg);
        let (bg, bd, fg) = match status_opt {
            Some(s) => status_colors(&pal, *s),
            None if *current => (pal.tok.accent_soft, pal.tok.accent, pal.tok.accent),
            None => (pal.tok.card2, pal.tok.border, pal.tok.muted),
        };
        c.rrect(cx, cy, chip_w, chip_h, 8, bg, Some(bd));
        let tw = c.text_w(tag, 10.5, FontRole::UiBold);
        c.label_mid(cx + ((chip_w - tw) / 2).max(c.s(4)), cy, chip_h, cx + chip_w - c.s(2), tag, 10.5, FontRole::UiBold, fg);
    }
    let rows = (STEP_COUNT as i32 + cols - 1) / cols;
    y += rows * chip_h + (rows - 1) * cg + c.s(12);

    // Live progress.
    if running {
        let idx = st.step.unwrap_or(0);
        let head = crate::i18n::checkup_step_label_tr(idx);
        y += c.wrapped(x, y, w, &head, 13.0, FontRole::UiBold, pal.tok.text);
        let sub = if st.live.is_empty() {
            crate::i18n::tr("Working...").to_string()
        } else {
            crate::i18n::checkup_live_tr(&st.live).into_owned()
        };
        let el = st.started.map_or(0.0, |t| t.elapsed().as_secs_f64());
        let right = crate::i18n::checkup_elapsed_tr(&stress_ui::fmt_mmss(el));
        let rw = c.text_w(&right, 11.5, FontRole::UiRegular);
        c.label(x + w - rw, y, x + w, &right, 11.5, FontRole::UiRegular, pal.tok.muted);
        y += c.label(x, y, x + w - rw - c.s(12), &sub, 11.5, FontRole::UiRegular, pal.tok.muted);
        y += c.s(6);
        let bar_h = c.s(8);
        c.rrect(x, y, w, bar_h, pal.tok.r_pill, pal.tok.card2, Some(pal.tok.border));
        let frac = ((st.done.len() as f32 + if st.done.len() == idx { st.frac } else { 0.0 }) / STEP_COUNT as f32).clamp(0.0, 1.0);
        let fw = (w as f32 * frac).round() as i32;
        if fw >= bar_h {
            c.rrect(x, y, fw, bar_h, pal.tok.r_pill, pal.tok.accent, None);
        }
        y += bar_h + c.s(4);
    }

    if st.sandbox {
        y += c.s(6);
        y += c.wrapped(
            x,
            y,
            w,
            &crate::i18n::checkup_sandbox_note(checkup::SANDBOX_SECS),
            11.5,
            FontRole::UiRegular,
            pal.warn_fg,
        );
    }
    if let Some(m) = st.message.as_deref() {
        y += c.s(8);
        let m_tr = crate::i18n::checkup_start_err_tr(m);
        y += c.wrapped(x, y, w, &m_tr, 12.0, FontRole::UiBold, pal.bad_fg);
    }
    y - y0
}

fn scorecard(c: &mut Ctx, st: &CheckupUi, x: i32, y0: i32, w: i32) -> i32 {
    let pal = *c.pal;
    let mut y = y0;
    y += c.wrapped(
        x,
        y,
        w,
        crate::i18n::tr("What's Good · What's Off · Where to Look"),
        14.0,
        FontRole::UiBold,
        pal.tok.text,
    );
    y += c.s(10);

    // Verdict banner.
    let (headline, sub, bg, border, fg) = match &st.report {
        Some(r) => {
            let sub = crate::i18n::checkup_summary_sub(r);
            let (bg, bd, fg) = match r.overall {
                Overall::AllClear => (pal.good_bg, pal.good_border, pal.good_fg),
                Overall::Attention => (pal.warn_bg, pal.warn_border, pal.warn_fg),
                Overall::Critical => (pal.bad_bg, pal.tok.danger, pal.bad_fg),
                Overall::Stopped => (pal.tok.card2, pal.tok.border, pal.tok.text),
            };
            (crate::i18n::checkup_verdict_tr(r), sub, bg, bd, fg)
        }
        None => (
            crate::i18n::checkup_checking_head(st.done.len()),
            crate::i18n::tr("Results appear below as each step finishes.").to_string(),
            pal.info_bg,
            pal.info_border,
            pal.info_fg,
        ),
    };
    let bpad = c.s(14);
    let banner_tw = (w - bpad * 2 - c.s(4)).max(80);
    let was = c.draw;
    c.draw = false;
    let head_h = c.wrapped(x + bpad + c.s(4), 0, banner_tw, &headline, 17.0, FontRole::UiBold, fg);
    let sub_h = c.wrapped(x + bpad + c.s(4), 0, banner_tw, &sub, 11.5, FontRole::UiRegular, pal.tok.text);
    c.draw = was;
    let bh = bpad * 2 + head_h + c.s(4) + sub_h;
    c.rrect(x, y, w, bh, pal.tok.r_tile, bg, Some(border));
    if c.vis(y, bh) {
        let edge = match st.report.as_ref().map(|r| r.overall) {
            Some(Overall::AllClear) => pal.tok.success,
            Some(Overall::Attention) => pal.tok.warning,
            Some(Overall::Critical) => pal.tok.danger,
            _ => pal.tok.accent,
        };
        c.surf.fill_rect(x + c.s(1), y + c.s(8), c.s(4), bh - c.s(16), edge);
    }
    c.wrapped(x + bpad + c.s(4), y + bpad, banner_tw, &headline, 17.0, FontRole::UiBold, fg);
    c.wrapped(x + bpad + c.s(4), y + bpad + head_h + c.s(4), banner_tw, &sub, 11.5, FontRole::UiRegular, pal.tok.text);
    y += bh + c.s(14);

    // Rows: problems first.
    let rows = st.rows();
    let n_off = rows.iter().filter(|r| matches!(r.status, Status::Fail | Status::Warn)).count();
    let section = |c: &mut Ctx, y: &mut i32, title: &str| {
        *y += c.label(x, *y, x + w, title, 12.5, FontRole::UiBold, pal.tok.muted);
        *y += c.s(6);
    };
    for (i, r) in rows.iter().enumerate() {
        if i == 0 && n_off > 0 {
            section(c, &mut y, crate::i18n::tr("WHAT'S OFF · WHERE TO LOOK"));
        }
        if i == n_off && i < rows.len() {
            if n_off > 0 {
                y += c.s(6);
            }
            section(c, &mut y, crate::i18n::tr("WHAT'S GOOD"));
        }
        y += row(c, i, r, x, y, w) + c.s(8);
    }
    y - y0 - c.s(8)
}

fn row(c: &mut Ctx, i: usize, r: &CheckResult, x: i32, y: i32, w: i32) -> i32 {
    let pal = *c.pal;
    let pad = c.s(14);
    let pill_w = [Status::Pass, Status::Warn, Status::Fail, Status::Skip]
        .into_iter()
        .map(|s| c.text_w(crate::i18n::checkup_chip_status_tr(s), 11.0, FontRole::UiBold) + c.s(22))
        .max()
        .unwrap_or(0)
        .max(c.s(64));
    let pill_h = c.s(24);
    let btn_h = c.s(30);
    let btn_label = crate::i18n::tr("Open →");
    let btn_w = c.text_w(btn_label, 12.0, FontRole::UiBold) + c.s(36);
    let tx = x + pad + pill_w + c.s(14);
    let tw = ((x + w - pad - btn_w - c.s(16)) - tx).max(c.s(120));

    let title = format!("{}. {}", r.step, crate::i18n::tr(r.title));
    let metrics = crate::i18n::checkup_metrics_tr(&r.metrics);
    let advice = crate::i18n::checkup_where_to_look(&r.advice);

    // Measure the text column.
    let was = c.draw;
    c.draw = false;
    let title_h = c.wrapped(tx, 0, tw, &title, 13.0, FontRole::UiBold, pal.tok.text);
    let metrics_h = c.wrapped(tx, 0, tw, &metrics, 11.5, FontRole::UiRegular, pal.tok.muted);
    let advice_h = if advice.is_empty() { 0 } else { c.s(4) + c.wrapped(tx, 0, tw, &advice, 11.5, FontRole::UiBold, pal.tok.text) };
    c.draw = was;
    let content_h = title_h + c.s(3) + metrics_h + advice_h;
    let h = content_h.max(btn_h) + pad * 2 - c.s(4);

    let bg = match r.status {
        Status::Fail => mix_rgb(pal.tok.card2, pal.bad_bg, 0.55),
        Status::Warn => mix_rgb(pal.tok.card2, pal.warn_bg, 0.55),
        _ => pal.tok.card2,
    };
    c.rrect(x, y, w, h, pal.tok.r_tile, bg, Some(pal.tok.border));
    if c.vis(y, h) {
        c.surf.fill_rect(x + c.s(1), y + c.s(8), c.s(4), h - c.s(16), edge_color(&pal, r.status));
    }
    let top = y + pad - c.s(2);
    // Pill.
    let (pbg, pbd, pfg) = status_colors(&pal, r.status);
    c.rrect(x + pad, top, pill_w, pill_h, pal.tok.r_pill, pbg, Some(pbd));
    let pl = crate::i18n::checkup_chip_status_tr(r.status);
    let plw = c.text_w(pl, 11.0, FontRole::UiBold);
    c.label_mid(x + pad + (pill_w - plw) / 2, top, pill_h, x + pad + pill_w, pl, 11.0, FontRole::UiBold, pfg);
    // Text column.
    let mut ty = top;
    ty += c.wrapped(tx, ty, tw, &title, 13.0, FontRole::UiBold, pal.tok.text) + c.s(3);
    ty += c.wrapped(tx, ty, tw, &metrics, 11.5, FontRole::UiRegular, pal.tok.muted);
    if !advice.is_empty() {
        let col = if r.status == Status::Fail { pal.bad_fg } else if r.status == Status::Warn { pal.warn_fg } else { pal.tok.muted };
        c.wrapped(tx, ty + c.s(4), tw, &advice, 11.5, FontRole::UiBold, col);
    }
    // Open button.
    let kind = if matches!(r.status, Status::Fail | Status::Warn) { BtnKind::Primary } else { BtnKind::Secondary };
    button(c, HitId::CheckupOpen(i), btn_label, x + w - pad - btn_w, top, btn_h, 12.0, kind, btn_w);
    h
}

/// Nav icon fallback: clipboard with a check mark.
pub(super) fn draw_glyph(surf: &mut ShmSurface, x: i32, y: i32, s: i32, col: Rgb) {
    let f = s as f32;
    let st = (f / 10.0).max(1.5);
    let t = st.round().max(1.0) as i32;
    let gx = |u: f32| x as f32 + u * f;
    let gy = |v: f32| y as f32 + v * f;
    surf.stroke_rect(gx(0.18) as i32, gy(0.14) as i32, (f * 0.64) as i32, (f * 0.76) as i32, t, col);
    surf.fill_rect(gx(0.36) as i32, gy(0.06) as i32, (f * 0.28) as i32, (f * 0.14) as i32, col);
    draw_line_aa(surf, gx(0.32), gy(0.52), gx(0.45), gy(0.66), st, col);
    draw_line_aa(surf, gx(0.45), gy(0.66), gx(0.70), gy(0.36), st, col);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(step: usize, status: Status, jump: Jump) -> CheckResult {
        CheckResult {
            step,
            id: "x",
            title: "t",
            status,
            metrics: String::new(),
            advice: String::new(),
            open: String::new(),
            elapsed_ms: 0,
            jump,
        }
    }

    #[test]
    fn mouseup_controls_open_targets_and_events() {
        let mut st = CheckupUi::new(true);
        assert!(is_mouseup_hit(HitId::CheckupRun) && is_mouseup_hit(HitId::CheckupOpen(0)));
        assert!(!is_mouseup_hit(HitId::StressStartStop));
        assert_eq!(st.click(HitId::CheckupRun), CheckupAction::Start);
        st.click(HitId::CheckupMode(true));
        assert!(st.quick);
        st.on_event(Event::Step { index: 0 });
        st.on_event(Event::Live { index: 0, detail: "x".into(), frac: 0.5 });
        assert_eq!((st.step, st.live.as_str()), (Some(0), "x"));
        st.on_event(Event::Done(res(1, Status::Pass, Jump::Settings(checkup::DISPLAY_ARGS))));
        st.on_event(Event::Done(res(2, Status::Warn, Jump::Settings(checkup::USB_ARGS))));
        st.on_event(Event::Done(res(4, Status::Fail, Jump::Tab(crate::STRESS_TAB))));
        // Scorecard order: issue, warning, pass.
        assert_eq!(st.click(HitId::CheckupOpen(0)), CheckupAction::Open(Jump::Tab(crate::STRESS_TAB)));
        assert_eq!(st.click(HitId::CheckupOpen(1)), CheckupAction::Open(Jump::Settings(checkup::USB_ARGS)));
        assert_eq!(st.click(HitId::CheckupOpen(9)), CheckupAction::None);
        let opts = st.options();
        let report = checkup::build_report(st.done.clone(), false, &opts, Duration::from_secs(1));
        st.on_finished(report);
        assert_eq!(st.nav_severity(), CheckSeverity::Fail);
        assert!(st.options().sandbox);
    }
}
