//! Stress & Stability tab: mode tiles, option pills, Start / STOP button, and the live
//! telemetry dashboard. A child module of `ui`, so it reuses the tab's palette and helpers.

use super::*;
use crate::stress::{
    self, CoreSel, Notify, StressConfig, StressHandle, StressKind, StressSnapshot,
};

pub(super) const DURATIONS: [(&str, Option<u64>); 5] = [
    ("1 min", Some(60)),
    ("5 min", Some(300)),
    ("15 min", Some(900)),
    ("30 min", Some(1800)),
    ("Manual (∞)", None),
];

const CPU_OPTS: [(&str, CoreSel); 3] = [
    ("All Cores", CoreSel::All),
    ("Half Cores", CoreSel::Half),
    ("Single Core", CoreSel::Single),
];
const RAM_OPTS: [(&str, u8); 3] = [("25%", 25), ("50%", 50), ("75% RAM", 75)];
const CUTOFF_OPTS: [(&str, f32); 2] = [("92 °C", 92.0), ("95 °C", 95.0)];

pub(super) struct StressUi {
    pub kind: StressKind,
    pub dur_idx: usize,
    pub cores: CoreSel,
    pub ram_pct: u8,
    pub gpu_cutoff: f32,
    pub handle: Option<StressHandle>,
    pub snap: Option<StressSnapshot>,
    pub message: Option<String>,
    /// Control under the pointer at ButtonPress; it fires only if released on the same control.
    pub pressed: Option<HitId>,
    pub sandbox: bool,
}

impl StressUi {
    pub fn new(sandbox: bool) -> Self {
        Self {
            kind: StressKind::Cpu,
            dur_idx: 1,
            cores: CoreSel::All,
            ram_pct: 25,
            gpu_cutoff: stress::DEFAULT_GPU_CUTOFF_C,
            handle: None,
            snap: None,
            message: None,
            pressed: None,
            sandbox,
        }
    }

    pub fn running(&self) -> bool {
        self.handle.is_some()
    }

    pub fn config(&self) -> StressConfig {
        let mut c = StressConfig::new(self.kind);
        c.duration = DURATIONS[self.dur_idx.min(DURATIONS.len() - 1)]
            .1
            .map(Duration::from_secs);
        c.cores = self.cores;
        c.ram_pct = self.ram_pct;
        c.gpu_cutoff_c = self.gpu_cutoff;
        c.sandbox = c.sandbox || self.sandbox;
        c
    }

    pub fn start(&mut self, notify: Option<Notify>) {
        if self.running() {
            return;
        }
        self.message = None;
        match StressHandle::start(self.config(), notify) {
            Ok(h) => {
                self.snap = Some(h.snapshot());
                self.handle = Some(h);
            }
            Err(e) => self.message = Some(e),
        }
    }

    /// Ask a running test to stop; the supervisor's final tick finishes the teardown.
    pub fn request_stop(&mut self, why: &str) {
        if let Some(h) = self.handle.as_ref() {
            h.request_stop(why);
        }
    }

    /// Refresh the live snapshot; join the threads once the supervisor reports the end.
    pub fn tick(&mut self) {
        let Some(h) = self.handle.as_ref() else {
            return;
        };
        if h.is_finished() {
            if let Some(h) = self.handle.take() {
                self.snap = Some(h.join("Stopped by user"));
            }
        } else {
            self.snap = Some(h.snapshot());
        }
    }

    /// Stop and join synchronously (window closing / process exit).
    pub fn shutdown(&mut self, why: &str) {
        if let Some(h) = self.handle.take() {
            self.snap = Some(h.join(why));
        }
    }

    pub fn nav_severity(&self) -> CheckSeverity {
        match self.snap.as_ref() {
            Some(s) if s.verdict == "UNSTABLE" => CheckSeverity::Fail,
            Some(s) if s.verdict == "THERMAL STOP" => CheckSeverity::Warn,
            Some(s) if s.finished && s.verdict == "STABLE" => CheckSeverity::Pass,
            _ => CheckSeverity::Info,
        }
    }

    /// Apply a released control. Returns `true` when a test should start.
    pub fn click(&mut self, id: HitId) -> bool {
        let running = self.running();
        match id {
            HitId::StressMode(i) if !running => {
                if let Some(&k) = StressKind::ALL.get(i) {
                    self.kind = k;
                    self.message = None;
                }
            }
            HitId::StressDur(i) if !running && i < DURATIONS.len() => self.dur_idx = i,
            HitId::StressOpt(i) if !running => match self.kind {
                StressKind::Cpu => {
                    if let Some(&(_, c)) = CPU_OPTS.get(i) {
                        self.cores = c;
                    }
                }
                StressKind::Ram => {
                    if let Some(&(_, p)) = RAM_OPTS.get(i) {
                        self.ram_pct = p;
                    }
                }
                StressKind::Gpu | StressKind::Power => {
                    if let Some(&(_, c)) = CUTOFF_OPTS.get(i) {
                        self.gpu_cutoff = c;
                    }
                }
            },
            HitId::StressStartStop => {
                if running {
                    self.request_stop("Stopped by user");
                } else {
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    fn option_labels(&self) -> (&'static str, Vec<(&'static str, bool)>) {
        match self.kind {
            StressKind::Cpu => (
                "Cores",
                CPU_OPTS.iter().map(|(l, c)| (*l, *c == self.cores)).collect(),
            ),
            StressKind::Ram => (
                "RAM slice",
                RAM_OPTS.iter().map(|(l, p)| (*l, *p == self.ram_pct)).collect(),
            ),
            StressKind::Gpu | StressKind::Power => (
                "GPU cutoff",
                CUTOFF_OPTS
                    .iter()
                    .map(|(l, c)| (*l, (*c - self.gpu_cutoff).abs() < 0.1))
                    .collect(),
            ),
        }
    }
}

pub(super) fn is_mouseup_hit(id: HitId) -> bool {
    matches!(
        id,
        HitId::StressMode(_) | HitId::StressDur(_) | HitId::StressOpt(_) | HitId::StressStartStop
    )
}

fn ceil_div(a: i32, b: i32) -> i32 {
    (a + b.max(1) - 1) / b.max(1)
}

pub(super) fn fmt_mmss(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

// ---------------------------------------------------------------------------
// Painter: one code path both measures (draw = false) and paints (draw = true)
// ---------------------------------------------------------------------------

pub(super) struct Ctx<'a> {
    pub surf: &'a mut ShmSurface,
    pub text: &'a mut TextEngine,
    pub pal: &'a Palette,
    pub scale: f32,
    pub hits: &'a mut Vec<HitZone>,
    pub hover: Option<HitId>,
    pub pressed: Option<HitId>,
    pub vp0: i32,
    pub vp1: i32,
    pub draw: bool,
}

impl Ctx<'_> {
    pub fn s(&self, v: i32) -> i32 {
        px_i(v, self.scale)
    }

    pub fn vis(&self, y: i32, h: i32) -> bool {
        self.draw && y + h >= self.vp0 && y <= self.vp1
    }

    pub fn line_h(&mut self, size: f32, role: FontRole) -> i32 {
        self.text.layout_line("Ag", size, self.scale, role).line_height_phys
    }

    pub fn text_w(&mut self, s: &str, size: f32, role: FontRole) -> i32 {
        self.text.layout_line(s, size, self.scale, role).width_phys
    }

    /// One line with its top at `y`; returns the line height.
    #[allow(clippy::too_many_arguments)]
    pub fn label(&mut self, x: i32, y: i32, clip_x: i32, s: &str, size: f32, role: FontRole, col: Rgb) -> i32 {
        let m = self.text.layout_line("Ag", size, self.scale, role);
        if self.vis(y, m.line_height_phys) {
            self.surf
                .draw_text(self.text, x, y + m.ascent_phys, clip_x, s, size, self.scale, role, col);
        }
        m.line_height_phys
    }

    /// Text vertically centred in a box.
    #[allow(clippy::too_many_arguments)]
    pub fn label_mid(&mut self, x: i32, y: i32, h: i32, clip_x: i32, s: &str, size: f32, role: FontRole, col: Rgb) {
        let m = self.text.layout_line("Ag", size, self.scale, role);
        if self.vis(y, h) {
            let by = y + (h + m.ascent_phys - m.descent_phys) / 2;
            self.surf
                .draw_text(self.text, x, by, clip_x, s, size, self.scale, role, col);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn wrapped(&mut self, x: i32, y: i32, w: i32, s: &str, size: f32, role: FontRole, col: Rgb) -> i32 {
        if self.draw {
            draw_wrapped_block(
                self.surf, self.text, s, x, y, w, size, self.scale, role, col, self.vp0, self.vp1,
            )
        } else {
            measure_wrapped_height(self.text, s, w, size, self.scale, role)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rrect(&mut self, x: i32, y: i32, w: i32, h: i32, r_lpx: i32, fill: Rgb, border: Option<Rgb>) {
        if !self.vis(y, h) {
            return;
        }
        let r = ModernTokens::radius_px(r_lpx, w, h, self.scale);
        fill_rounded_rect(self.surf, x, y, w, h, r, fill);
        if let Some(b) = border {
            stroke_rounded_rect(self.surf, x, y, w, h, r, self.s(1), b);
        }
    }

    pub fn hit(&mut self, id: HitId, x: i32, y: i32, w: i32, h: i32, enabled: bool) {
        if self.draw {
            push_clipped_hit(self.hits, id, Rect::new(x, y, w, h), enabled, self.vp0, self.vp1);
        }
    }

    /// Card with padding; `body` runs once to measure and once to paint.
    pub fn card(&mut self, x: i32, y: i32, w: i32, mut body: impl FnMut(&mut Self, i32, i32, i32) -> i32) -> i32 {
        let px = self.s(18);
        let py = self.s(14);
        let was = self.draw;
        self.draw = false;
        let inner_h = body(self, x + px, y + py, w - px * 2);
        self.draw = was;
        let h = inner_h + py * 2;
        if self.vis(y, h) {
            draw_card(self.surf, x, y, w, h, self.scale, &self.pal.tok);
        }
        if was {
            body(self, x + px, y + py, w - px * 2);
        }
        h
    }

    /// Selectable pill: accent when selected, outlined otherwise. Returns its width.
    #[allow(clippy::too_many_arguments)]
    pub fn pill(&mut self, id: HitId, label: &str, x: i32, y: i32, h: i32, selected: bool, enabled: bool) -> i32 {
        let role = if selected {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let w = self.text_w(label, 12.0, role) + self.s(26);
        let pal = *self.pal;
        let hov = enabled && (self.hover == Some(id) || self.pressed == Some(id));
        let (bg, border, fg) = if selected {
            let bg = if hov { pal.accent_hover } else { pal.tok.accent };
            (bg, None, pal.tok.accent_ink)
        } else if !enabled {
            (pal.tok.card2, Some(pal.tok.border), pal.text_disabled)
        } else if hov {
            (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
        } else {
            (pal.tok.card2, Some(pal.tok.border), pal.tok.text)
        };
        let fg = if selected && !enabled {
            mix_rgb(fg, bg, 0.25)
        } else {
            fg
        };
        self.rrect(x, y, w, h, pal.tok.r_pill, bg, border);
        let tw = self.text_w(label, 12.0, role);
        self.label_mid(x + (w - tw) / 2, y, h, x + w, label, 12.0, role, fg);
        self.hit(id, x, y, w, h, enabled);
        w
    }
}

// ---------------------------------------------------------------------------
// Tab body
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_stress_tab(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    hits: &mut Vec<HitZone>,
    hover: Option<HitId>,
    st: &StressUi,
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
    let h2 = c.card(x, y + h1 + gap, w, |c, ix, iy, iw| telemetry(c, st, ix, iy, iw));
    h1 + gap + h2
}

fn controls(c: &mut Ctx, st: &StressUi, x: i32, y0: i32, w: i32) -> i32 {
    let pal = *c.pal;
    let running = st.running();
    let mut y = y0;
    y += c.label(
        x,
        y,
        x + w,
        crate::i18n::tr("Hardware Stress & Stability"),
        14.0,
        FontRole::UiBold,
        pal.tok.text,
    );
    y += c.s(2);
    y += c.wrapped(
        x,
        y,
        w,
        crate::i18n::tr("Finds unstable overclocks, undervolts, memory timings and weak cooling. Every test stops itself at its thermal limit, and Esc stops it at once."),
        11.5,
        FontRole::UiRegular,
        pal.tok.muted,
    );
    y += c.s(12);

    // Mode tiles: 4 in a row when every title/subtitle fits cleanly, 2 x 2 when narrow/longer.
    let tgap = c.s(10);
    let mut max_mode_tw = 0i32;
    for (i, kind) in StressKind::ALL.iter().enumerate() {
        let lw = c.text_w(crate::i18n::tr(kind.label()), 13.0, FontRole::UiBold);
        let sw = c.text_w(crate::i18n::stress_mode_subtitle(i), 11.0, FontRole::UiRegular);
        max_mode_tw = max_mode_tw.max(lw).max(sw);
    }
    let min_tile_w = (max_mode_tw + c.s(54)).max(c.s(150));
    let cols = if (w - tgap * 3) / 4 >= min_tile_w { 4 } else { 2 };
    let tw = (w - tgap * (cols - 1)) / cols;
    let th = c.s(66);
    for (i, kind) in StressKind::ALL.iter().enumerate() {
        let col = i as i32 % cols;
        let row = i as i32 / cols;
        let tx = x + col * (tw + tgap);
        let ty = y + row * (th + tgap);
        let id = HitId::StressMode(i);
        let sel = *kind == st.kind;
        let enabled = !running;
        let hov = enabled && (c.hover == Some(id) || c.pressed == Some(id));
        let (bg, border) = if sel {
            (pal.tok.accent_soft, pal.tok.accent)
        } else if hov {
            (pal.tok.hover, pal.tok.border_strong)
        } else {
            (pal.tok.card2, pal.tok.border)
        };
        c.rrect(tx, ty, tw, th, pal.tok.r_tile, bg, None);
        if c.vis(ty, th) {
            let r = ModernTokens::radius_px(pal.tok.r_tile, tw, th, c.scale);
            let bw = if sel { c.s(2) } else { c.s(1) };
            stroke_rounded_rect(c.surf, tx, ty, tw, th, r, bw, border);
            draw_mode_glyph(c.surf, i, tx + c.s(14), ty + c.s(14), c.s(18), if sel { pal.tok.accent } else { pal.tok.muted });
        }
        let title_col = if !enabled && !sel { pal.text_disabled } else { pal.tok.text };
        let lx = tx + c.s(42);
        c.label(lx, ty + c.s(13), tx + tw - c.s(8), crate::i18n::tr(kind.label()), 13.0, FontRole::UiBold, title_col);
        c.label(
            lx,
            ty + c.s(36),
            tx + tw - c.s(8),
            crate::i18n::stress_mode_subtitle(i),
            11.0,
            FontRole::UiRegular,
            if enabled || sel { pal.tok.muted } else { pal.text_disabled },
        );
        c.hit(id, tx, ty, tw, th, enabled);
    }
    let rows = ceil_div(StressKind::ALL.len() as i32, cols);
    y += rows * th + (rows - 1) * tgap + c.s(14);

    // Option rows.
    let ph = c.s(28);
    let pgap = c.s(8);
    let dur_title = crate::i18n::tr("Duration");
    let (otitle_key, opts_raw) = st.option_labels();
    let otitle = crate::i18n::tr(otitle_key);
    let label_w = c
        .text_w(dur_title, 11.5, FontRole::UiBold)
        .max(c.text_w(otitle, 11.5, FontRole::UiBold))
        .saturating_add(c.s(14))
        .max(c.s(92));
    let option_row = |c: &mut Ctx, y: i32, title: &str, items: &[(&str, bool)], mk: fn(usize) -> HitId| -> i32 {
        c.label_mid(x, y, ph, x + label_w, title, 11.5, FontRole::UiBold, pal.tok.muted);
        let mut px = x + label_w;
        let mut py = y;
        for (i, (lbl, sel)) in items.iter().enumerate() {
            let role = if *sel { FontRole::UiBold } else { FontRole::UiRegular };
            let pw = c.text_w(lbl, 12.0, role) + c.s(26);
            if px + pw > x + w && px > x + label_w {
                px = x + label_w;
                py += ph + pgap;
            }
            px += c.pill(mk(i), lbl, px, py, ph, *sel, !running) + pgap;
        }
        py + ph - y
    };
    let durs: Vec<(&str, bool)> = DURATIONS
        .iter()
        .enumerate()
        .map(|(i, (l, _))| (crate::i18n::tr(l), i == st.dur_idx))
        .collect();
    y += option_row(c, y, dur_title, &durs, HitId::StressDur) + c.s(10);
    let opts: Vec<(&str, bool)> = opts_raw
        .into_iter()
        .map(|(l, s)| (crate::i18n::tr(l), s))
        .collect();
    y += option_row(c, y, otitle, &opts, HitId::StressOpt) + c.s(16);

    // Primary action.
    let bh = c.s(44);
    let label = if running {
        crate::i18n::tr("STOP TEST")
    } else {
        crate::i18n::tr("Start Test")
    };
    let bw = (c.text_w(label, 14.0, FontRole::UiBold) + c.s(64)).max(c.s(200));
    let id = HitId::StressStartStop;
    let hov = c.hover == Some(id) || c.pressed == Some(id);
    let bg = if running {
        if hov {
            mix_rgb(pal.tok.danger, (0, 0, 0), 0.14)
        } else {
            pal.tok.danger
        }
    } else if hov {
        pal.accent_hover
    } else {
        pal.tok.accent
    };
    let fg = if running { (255, 255, 255) } else { pal.tok.accent_ink };
    c.rrect(x, y, bw, bh, pal.tok.r_pill, bg, None);
    let tw = c.text_w(label, 14.0, FontRole::UiBold);
    c.label_mid(x + (bw - tw) / 2, y, bh, x + bw, label, 14.0, FontRole::UiBold, fg);
    c.hit(id, x, y, bw, bh, true);

    let hint_x = x + bw + c.s(16);
    let avail_hint = x + w - hint_x;
    let cfg = st.config().normalized();
    let hint1 = crate::i18n::stress_cutoff_hint(st.kind, cfg.cpu_cutoff_c, cfg.gpu_cutoff_c);
    let hint2 = if running {
        crate::i18n::tr("Esc or STOP TEST ends the run and frees every thread.")
    } else {
        crate::i18n::tr("Leaving this tab or closing the window stops a running test.")
    };
    if avail_hint >= c.s(220) {
        let was = c.draw;
        c.draw = false;
        let h1 = c.wrapped(hint_x, 0, avail_hint, &hint1, 11.5, FontRole::UiBold, pal.tok.text);
        let h2 = c.wrapped(hint_x, 0, avail_hint, hint2, 11.5, FontRole::UiRegular, pal.tok.muted);
        c.draw = was;
        let hints_h = h1 + h2;
        let hy = y + ((bh - hints_h) / 2).max(0);
        c.wrapped(hint_x, hy, avail_hint, &hint1, 11.5, FontRole::UiBold, pal.tok.text);
        c.wrapped(hint_x, hy + h1, avail_hint, hint2, 11.5, FontRole::UiRegular, pal.tok.muted);
        y += bh.max(hints_h);
    } else {
        y += bh + c.s(8);
        y += c.wrapped(x, y, w, &hint1, 11.5, FontRole::UiBold, pal.tok.text);
        y += c.wrapped(x, y, w, hint2, 11.5, FontRole::UiRegular, pal.tok.muted);
    }

    if st.sandbox {
        y += c.s(10);
        y += c.wrapped(
            x,
            y,
            w,
            &crate::i18n::stress_sandbox_note(
                stress::SANDBOX_MAX_SECS,
                stress::SANDBOX_MAX_THREADS,
                stress::SANDBOX_MAX_RAM_BYTES / (1024 * 1024),
            ),
            11.5,
            FontRole::UiRegular,
            pal.warn_fg,
        );
    }
    if let Some(m) = st.message.as_deref() {
        y += c.s(10);
        let m_tr = crate::i18n::stress_reason_tr(m);
        y += c.wrapped(x, y, w, &m_tr, 12.0, FontRole::UiBold, pal.bad_fg);
    }
    y - y0
}

/// Small line glyphs for the four mode tiles (no icon files needed).
pub(super) fn draw_mode_glyph(surf: &mut ShmSurface, mode: usize, x: i32, y: i32, s: i32, col: Rgb) {
    let f = s as f32;
    let st = (f / 9.0).max(1.5);
    let gx = |u: f32| x as f32 + u * f;
    let gy = |v: f32| y as f32 + v * f;
    let t = st.round().max(1.0) as i32;
    match mode {
        0 => {
            // Chip with pins.
            surf.stroke_rect(gx(0.22) as i32, gy(0.22) as i32, (f * 0.56) as i32, (f * 0.56) as i32, t, col);
            for k in 0..3 {
                let o = 0.32 + 0.18 * k as f32;
                surf.fill_rect(gx(o) as i32, gy(0.04) as i32, t, (f * 0.16) as i32, col);
                surf.fill_rect(gx(o) as i32, gy(0.80) as i32, t, (f * 0.16) as i32, col);
                surf.fill_rect(gx(0.04) as i32, gy(o) as i32, (f * 0.16) as i32, t, col);
                surf.fill_rect(gx(0.80) as i32, gy(o) as i32, (f * 0.16) as i32, t, col);
            }
        }
        1 => {
            // Memory stick.
            surf.stroke_rect(gx(0.04) as i32, gy(0.28) as i32, (f * 0.92) as i32, (f * 0.40) as i32, t, col);
            for k in 0..4 {
                let o = 0.14 + 0.20 * k as f32;
                surf.fill_rect(gx(o) as i32, gy(0.38) as i32, (f * 0.12) as i32, (f * 0.20) as i32, col);
            }
            for k in 0..6 {
                let o = 0.10 + 0.15 * k as f32;
                surf.fill_rect(gx(o) as i32, gy(0.72) as i32, t, (f * 0.14) as i32, col);
            }
        }
        2 => {
            // Card with fan.
            surf.stroke_rect(gx(0.04) as i32, gy(0.22) as i32, (f * 0.92) as i32, (f * 0.52) as i32, t, col);
            let cx = gx(0.36);
            let cy = gy(0.48);
            let r = f * 0.15;
            let mut prev = None;
            for d in (0..=360).step_by(30) {
                let a = (d as f32).to_radians();
                let p = (cx + r * a.cos(), cy + r * a.sin());
                if let Some((lx, ly)) = prev {
                    draw_line_aa(surf, lx, ly, p.0, p.1, st, col);
                }
                prev = Some(p);
            }
            surf.fill_rect(gx(0.62) as i32, gy(0.36) as i32, (f * 0.24) as i32, t, col);
            surf.fill_rect(gx(0.62) as i32, gy(0.54) as i32, (f * 0.24) as i32, t, col);
            surf.fill_rect(gx(0.12) as i32, gy(0.74) as i32, t, (f * 0.16) as i32, col);
        }
        _ => {
            // Lightning bolt.
            let pts = [(0.62, 0.04), (0.24, 0.54), (0.50, 0.54), (0.38, 0.96), (0.78, 0.40), (0.52, 0.40), (0.62, 0.04)];
            for w in pts.windows(2) {
                draw_line_aa(surf, gx(w[0].0), gy(w[0].1), gx(w[1].0), gy(w[1].1), st, col);
            }
        }
    }
}

struct Tile {
    label: &'static str,
    value: String,
    sub: String,
    col: Option<Rgb>,
}

fn tile(label: &'static str, value: String, sub: impl Into<String>) -> Tile {
    Tile {
        label,
        value,
        sub: sub.into(),
        col: None,
    }
}

fn temp_col(pal: &Palette, t: Option<f32>, cutoff: f32) -> Option<Rgb> {
    let t = t?;
    if t >= cutoff {
        Some(pal.bad_fg)
    } else if t >= cutoff - 8.0 {
        Some(pal.warn_fg)
    } else {
        None
    }
}

fn o(v: Option<f32>, prec: usize) -> String {
    v.map_or_else(|| "—".into(), |x| format!("{x:.prec$}"))
}

fn tiles_for(pal: &Palette, kind: StressKind, s: Option<&StressSnapshot>) -> Vec<Tile> {
    let none = || "—".to_string();
    let cpu_temp = |s: Option<&StressSnapshot>| {
        let mut t = tile(
            crate::i18n::tr("CPU TEMP"),
            s.map_or_else(none, |s| o(s.cpu_temp_c, 0) + if s.cpu_temp_c.is_some() { " °C" } else { "" }),
            s.map_or_else(
                || crate::i18n::stress_tile_cutoff(stress::DEFAULT_CPU_CUTOFF_C),
                |s| crate::i18n::stress_tile_peak_cutoff(&o(s.cpu_peak_temp_c, 0), s.cpu_cutoff_c),
            ),
        );
        t.col = s.and_then(|s| temp_col(pal, s.cpu_temp_c, s.cpu_cutoff_c));
        t
    };
    let cpu_mhz = |s: Option<&StressSnapshot>| {
        tile(
            crate::i18n::tr("CPU CLOCK"),
            s.map_or_else(none, |s| o(s.cpu_mhz, 0)),
            crate::i18n::tr("MHz, average"),
        )
    };
    let cpu_w = |s: Option<&StressSnapshot>| {
        tile(
            crate::i18n::tr("CPU PACKAGE"),
            s.map_or_else(none, |s| o(s.cpu_watts, 0) + if s.cpu_watts.is_some() { " W" } else { "" }),
            if s.is_some_and(|s| s.cpu_watts.is_none()) {
                crate::i18n::tr("energy counter not readable")
            } else {
                crate::i18n::tr("watts")
            },
        )
    };
    let hw = |s: Option<&StressSnapshot>| {
        let mut t = tile(
            crate::i18n::tr("HW ERRORS"),
            s.map_or_else(none, |s| s.hw_errors_delta.map_or("—".into(), |v| v.to_string())),
            crate::i18n::tr("machine-check / ECC Δ"),
        );
        if s.and_then(|s| s.hw_errors_delta).unwrap_or(0) > 0 {
            t.col = Some(pal.bad_fg);
        }
        t
    };
    let gpu = s.and_then(|s| s.gpu.as_ref());
    let sens = gpu.and_then(|g| g.sensors.as_ref());
    let gpu_temp = || {
        let mut t = tile(
            crate::i18n::tr("GPU TEMP"),
            sens.and_then(|x| x.temp_c).map_or_else(none, |v| format!("{v:.0} °C")),
            s.map_or_else(
                || crate::i18n::stress_tile_cutoff(stress::DEFAULT_GPU_CUTOFF_C),
                |s| crate::i18n::stress_tile_cutoff(s.gpu_cutoff_c),
            ),
        );
        t.col = s.and_then(|s| temp_col(pal, sens.and_then(|x| x.temp_c), s.gpu_cutoff_c));
        t
    };
    let gpu_load = || {
        tile(
            crate::i18n::tr("GPU LOAD"),
            sens.and_then(|x| x.load_pct).map_or_else(none, |v| format!("{v:.0} %")),
            crate::i18n::tr("utilisation"),
        )
    };
    let gpu_w = || {
        tile(
            crate::i18n::tr("GPU POWER"),
            sens.and_then(|x| x.watts).map_or_else(none, |v| format!("{v:.0} W")),
            crate::i18n::tr("board watts"),
        )
    };
    let fps = || {
        tile(
            crate::i18n::tr("FPS"),
            gpu.map_or_else(none, |g| format!("{:.1}", g.fps)),
            gpu.map_or_else(|| crate::i18n::tr("offscreen render").to_string(), |g| g.resolution.clone()),
        )
    };
    let fan = || {
        tile(
            crate::i18n::tr("FAN"),
            sens.and_then(|x| x.fan_pct).map_or_else(none, |v| format!("{v:.0} %")),
            crate::i18n::tr("GPU fan duty"),
        )
    };
    let clocks = || {
        tile(
            crate::i18n::tr("CORE / MEM"),
            sens.map_or_else(none, |x| format!("{} / {}", o(x.core_mhz, 0), o(x.mem_mhz, 0))),
            crate::i18n::tr("MHz"),
        )
    };
    let throttle = || {
        let v = sens.and_then(|x| x.throttle.clone());
        let mut t = tile(
            crate::i18n::tr("THROTTLING"),
            match v.as_deref() {
                None => "—".into(),
                Some("") => crate::i18n::tr("None").into(),
                Some(r) => crate::i18n::stress_throttle_val_tr(r).into_owned(),
            },
            crate::i18n::tr("clock limit reasons"),
        );
        if v.as_deref().is_some_and(|r| !r.is_empty()) {
            t.col = Some(pal.warn_fg);
        }
        t
    };
    let renderer = || {
        let mut t = tile(
            crate::i18n::tr("RENDERER"),
            gpu.map_or_else(none, |g| {
                if g.renderer.is_empty() {
                    "—".into()
                } else {
                    crate::i18n::stress_renderer_kind_tr(g.software).into()
                }
            }),
            gpu.map_or_else(String::new, |g| g.renderer.clone()),
        );
        if gpu.is_some_and(|g| g.software) {
            t.col = Some(pal.warn_fg);
        }
        t
    };
    let errs = |s: Option<&StressSnapshot>| {
        let n = s.map_or(0, |s| s.errors_total);
        let mut t = tile(
            crate::i18n::tr("ERRORS"),
            s.map_or_else(none, |_| n.to_string()),
            crate::i18n::tr("checksum + bit flips"),
        );
        t.col = s.is_some().then_some(if n > 0 { pal.bad_fg } else { pal.good_fg });
        t
    };
    match kind {
        StressKind::Cpu => {
            let it: u64 = s.map_or(0, |s| s.cores.iter().map(|c| c.iterations).sum());
            let pinned = s.map_or(0, |s| s.cores.iter().filter(|c| c.pinned).count());
            let n = s.map_or(0, |s| s.cores.len());
            vec![
                cpu_temp(s),
                cpu_mhz(s),
                cpu_w(s),
                tile(
                    crate::i18n::tr("CPU LOAD"),
                    s.map_or_else(none, |s| o(s.cpu_load_pct, 0) + if s.cpu_load_pct.is_some() { " %" } else { "" }),
                    crate::i18n::tr("whole system"),
                ),
                tile(
                    crate::i18n::tr("CHECKED BATCHES"),
                    s.map_or_else(none, |_| it.to_string()),
                    crate::i18n::tr("vs golden checksums"),
                ),
                tile(
                    crate::i18n::tr("THREADS"),
                    s.map_or_else(none, |_| n.to_string()),
                    crate::i18n::stress_tile_pinned(pinned),
                ),
                errs(s),
                hw(s),
            ]
        }
        StressKind::Ram => {
            let r = s.and_then(|s| s.ram.as_ref());
            let mut flips = tile(
                crate::i18n::tr("BIT-FLIP ERRORS"),
                r.map_or_else(none, |r| r.bit_errors.to_string()),
                if r.is_some_and(|r| r.bit_errors > 0) {
                    crate::i18n::tr("UNSTABLE RAM")
                } else {
                    crate::i18n::tr("0 = pass")
                },
            );
            flips.col = r.map(|r| if r.bit_errors > 0 { pal.bad_fg } else { pal.good_fg });
            let unit_gib = crate::i18n::tr("GiB");
            let unit_gbps = crate::i18n::tr("GB/s");
            vec![
                tile(
                    crate::i18n::tr("TESTED"),
                    r.map_or_else(none, |r| format!("{:.2} {unit_gib}", r.tested_gib)),
                    crate::i18n::tr("safe slice of free RAM"),
                ),
                tile(
                    crate::i18n::tr("PATTERN"),
                    r.map_or_else(none, |r| crate::i18n::tr_dyn_or(short_pattern(&r.pattern)).into_owned()),
                    r.map_or_else(
                        || crate::i18n::tr("4 patterns, cycling").into(),
                        |r| crate::i18n::tr_dyn_or(&r.pattern).into_owned(),
                    ),
                ),
                tile(
                    crate::i18n::tr("PASSES"),
                    r.map_or_else(none, |r| r.passes.to_string()),
                    crate::i18n::tr("completed patterns"),
                ),
                tile(
                    crate::i18n::tr("BANDWIDTH"),
                    r.map_or_else(none, |r| format!("{:.1} {unit_gbps}", r.gbps)),
                    r.map_or_else(String::new, |r| crate::i18n::stress_tile_threads(r.threads)),
                ),
                flips,
                cpu_temp(s),
                cpu_mhz(s),
                hw(s),
            ]
        }
        StressKind::Gpu => vec![gpu_temp(), gpu_load(), fps(), gpu_w(), fan(), clocks(), throttle(), renderer()],
        StressKind::Power => vec![cpu_temp(s), cpu_w(s), gpu_temp(), gpu_w(), gpu_load(), fps(), errs(s), hw(s)],
    }
}

fn short_pattern(label: &str) -> &str {
    match label {
        l if l.starts_with("All-Zeros") => "Zeros / Ones",
        l if l.starts_with("Alternating") => "Checkerboard",
        l if l.starts_with("64-Byte") => "Stride + Invert",
        l if l.starts_with("Xoshiro") => "Random Verify",
        l => l,
    }
}

fn telemetry(c: &mut Ctx, st: &StressUi, x: i32, y0: i32, w: i32) -> i32 {
    let pal = *c.pal;
    let snap = st.snap.as_ref();
    let shown_kind = snap.map_or(st.kind, |s| s.kind);
    let mut y = y0;
    y += c.label(
        x,
        y,
        x + w,
        crate::i18n::tr("Live Telemetry"),
        14.0,
        FontRole::UiBold,
        pal.tok.text,
    );
    y += c.s(10);

    // 1. Status banner.
    let (headline, detail, bg, border, fg) = match snap {
        None => (
            crate::i18n::tr("READY").to_string(),
            crate::i18n::tr("Choose a test and press Start Test. Live readings appear here twice a second.").to_string(),
            pal.tok.card2,
            pal.tok.border,
            pal.tok.text,
        ),
        Some(s) => {
            let detail = if s.errors_total > 0 {
                s.first_error
                    .as_deref()
                    .map(|e| crate::i18n::stress_reason_tr(e).into_owned())
                    .unwrap_or_default()
            } else if s.hw_errors_delta.unwrap_or(0) > 0 {
                crate::i18n::stress_mce_detail(s.hw_errors_delta.unwrap_or(0))
            } else if let Some(r) = &s.stop_reason {
                crate::i18n::stress_reason_tr(r).into_owned()
            } else if s.running {
                crate::i18n::stress_running_detail(s.kind)
            } else {
                String::new()
            };
            if s.errors_total > 0 || s.hw_errors_delta.unwrap_or(0) > 0 {
                let n = s.errors_total.max(s.hw_errors_delta.unwrap_or(0));
                (
                    crate::i18n::stress_error_banner_head(n),
                    detail,
                    pal.bad_bg,
                    pal.tok.danger,
                    pal.bad_fg,
                )
            } else if s.verdict == "THERMAL STOP" {
                (
                    crate::i18n::tr("STOPPED SAFELY").into(),
                    detail,
                    pal.warn_bg,
                    pal.warn_border,
                    pal.warn_fg,
                )
            } else {
                (
                    crate::i18n::tr("0 ERRORS — STABLE").into(),
                    detail,
                    pal.good_bg,
                    pal.good_border,
                    pal.good_fg,
                )
            }
        }
    };
    let bpad = c.s(14);
    let state_txt = match snap {
        Some(s) => crate::i18n::stress_banner_state_tr(s.running, &fmt_mmss(s.elapsed_s)),
        None => crate::i18n::tr("IDLE").into(),
    };
    let state_w = c.text_w(&state_txt, 11.5, FontRole::UiBold);
    let head_avail = (w - bpad * 2 - state_w - c.s(12)).max(80);
    let text_w = w - bpad * 2;
    let was = c.draw;
    c.draw = false;
    let head_h = c.wrapped(x + bpad, 0, head_avail, &headline, 18.0, FontRole::UiBold, fg);
    let det_h = if detail.is_empty() {
        0
    } else {
        c.s(4) + c.wrapped(x, 0, text_w, &detail, 11.5, FontRole::UiRegular, fg)
    };
    c.draw = was;
    let bh = bpad * 2 + head_h + det_h;
    c.rrect(x, y, w, bh, pal.tok.r_tile, bg, Some(border));
    if snap.is_some_and(|s| s.errors_total > 0 || s.hw_errors_delta.unwrap_or(0) > 0) && c.vis(y, bh) {
        // Thick crimson edge so an unstable result reads at a glance.
        c.surf.fill_rect(x + c.s(1), y + c.s(8), c.s(4), bh - c.s(16), pal.tok.danger);
    }
    c.wrapped(x + bpad, y + bpad, head_avail, &headline, 18.0, FontRole::UiBold, fg);
    let head_line_h = c.line_h(18.0, FontRole::UiBold);
    c.label_mid(x + w - bpad - state_w, y + bpad, head_line_h, x + w, &state_txt, 11.5, FontRole::UiBold, fg);
    if !detail.is_empty() {
        c.wrapped(
            x + bpad,
            y + bpad + head_h + c.s(4),
            text_w,
            &detail,
            11.5,
            FontRole::UiRegular,
            pal.tok.text,
        );
    }
    y += bh + c.s(12);

    // 2. Timer + countdown bar.
    let (left, right, frac) = match snap {
        None => (
            crate::i18n::tr("Elapsed 00:00").to_string(),
            format!(
                "{}{}",
                crate::i18n::tr("Duration: "),
                crate::i18n::tr(DURATIONS[st.dur_idx].0)
            ),
            0.0,
        ),
        Some(s) => {
            let right = match (s.duration_s, s.finished) {
                (_, true) => crate::i18n::tr("Done").to_string(),
                (Some(d), false) => crate::i18n::stress_remaining_tr(&fmt_mmss(d - s.elapsed_s)),
                (None, false) => crate::i18n::tr("Manual — runs until stopped").to_string(),
            };
            let frac = match s.duration_s {
                _ if s.finished => 1.0,
                Some(d) if d > 0.0 => (s.elapsed_s / d).clamp(0.0, 1.0),
                _ => 0.0,
            };
            (crate::i18n::checkup_elapsed_tr(&fmt_mmss(s.elapsed_s)), right, frac)
        }
    };
    let lh = c.label(x, y, x + w / 2, &left, 12.0, FontRole::UiBold, pal.tok.text);
    let rw = c.text_w(&right, 12.0, FontRole::UiRegular);
    c.label(x + w - rw, y, x + w, &right, 12.0, FontRole::UiRegular, pal.tok.muted);
    y += lh + c.s(6);
    let bar_h = c.s(8);
    c.rrect(x, y, w, bar_h, pal.tok.r_pill, pal.tok.card2, Some(pal.tok.border));
    let fill_w = ((w as f64) * frac).round() as i32;
    if fill_w >= bar_h {
        let col = if snap.is_some_and(|s| s.errors_total > 0) { pal.tok.danger } else { pal.tok.accent };
        c.rrect(x, y, fill_w, bar_h, pal.tok.r_pill, col, None);
    }
    y += bar_h + c.s(14);

    // 3. Stat tiles (dynamically 4 or 2 columns so translated labels/subtitles never clip).
    let tiles = tiles_for(&pal, shown_kind, snap);
    let tgap = c.s(10);
    let mut max_stat_w = 0i32;
    for t in &tiles {
        let lw = c.text_w(t.label, 10.0, FontRole::UiBold);
        let vw = c.text_w(&t.value, 17.0, FontRole::UiBold);
        let sw = c.text_w(&t.sub, 10.0, FontRole::UiRegular);
        max_stat_w = max_stat_w.max(lw).max(vw).max(sw);
    }
    let min_stat_w = (max_stat_w + c.s(26)).max(c.s(140));
    let cols = if (w - tgap * 3) / 4 >= min_stat_w { 4 } else { 2 };
    let tw = (w - tgap * (cols - 1)) / cols;
    let th = c.s(70);
    for (i, t) in tiles.iter().enumerate() {
        let tx = x + (i as i32 % cols) * (tw + tgap);
        let ty = y + (i as i32 / cols) * (th + tgap);
        c.rrect(tx, ty, tw, th, pal.tok.r_tile, pal.tok.card2, Some(pal.tok.border));
        let ip = c.s(12);
        c.label(tx + ip, ty + c.s(9), tx + tw - ip, t.label, 10.0, FontRole::UiBold, pal.tok.muted);
        c.label(tx + ip, ty + c.s(25), tx + tw - ip, &t.value, 17.0, FontRole::UiBold, t.col.unwrap_or(pal.tok.text));
        c.label(tx + ip, ty + c.s(50), tx + tw - ip, &t.sub, 10.0, FontRole::UiRegular, pal.tok.muted);
    }
    let rows = ceil_div(tiles.len() as i32, cols);
    y += rows * th + (rows - 1).max(0) * tgap + c.s(14);

    // 4. Sparkline.
    y += sparkline(c, snap, shown_kind, x, y, w);
    y += c.s(14);

    // 5. Per-core grid.
    if let Some(s) = snap.filter(|s| !s.cores.is_empty()) {
        let pinned = s.cores.iter().filter(|cs| cs.pinned).count();
        let bad = s.cores.iter().filter(|cs| cs.errors > 0).count();
        y += c.label(x, y, x + w, crate::i18n::tr("Per-Core Status"), 12.5, FontRole::UiBold, pal.tok.text);
        let sub_cores = crate::i18n::stress_cores_sub_tr(s.cores.len(), pinned, bad);
        y += c.wrapped(
            x,
            y,
            w,
            &sub_cores,
            11.0,
            FontRole::UiRegular,
            if bad > 0 { pal.bad_fg } else { pal.tok.muted },
        );
        y += c.s(8);
        let chip_h = c.s(28);
        let chip_w = c.s(58);
        let cg = c.s(6);
        let per_row = ((w + cg) / (chip_w + cg)).max(1);
        for (i, cs) in s.cores.iter().enumerate() {
            let cx = x + (i as i32 % per_row) * (chip_w + cg);
            let cy = y + (i as i32 / per_row) * (chip_h + cg);
            let (bg, bd, fg) = if cs.errors > 0 {
                (pal.tok.danger, pal.tok.danger, (255, 255, 255))
            } else if cs.iterations > 0 {
                (pal.good_bg, pal.good_border, pal.good_fg)
            } else {
                (pal.tok.card2, pal.tok.border, pal.tok.muted)
            };
            c.rrect(cx, cy, chip_w, chip_h, 6, bg, Some(bd));
            let lbl = if cs.errors > 0 {
                format!("C{} ✕{}", cs.cpu, cs.errors)
            } else {
                format!("C{}", cs.cpu)
            };
            let lw = c.text_w(&lbl, 11.0, FontRole::UiBold);
            c.label_mid(cx + (chip_w - lw) / 2, cy, chip_h, cx + chip_w, &lbl, 11.0, FontRole::UiBold, fg);
        }
        let rows = ceil_div(s.cores.len() as i32, per_row);
        y += rows * chip_h + (rows - 1).max(0) * cg + c.s(12);
    }

    // 6. Software renderer warning, notes.
    if let Some(g) = snap.and_then(|s| s.gpu.as_ref()) {
        if g.software {
            y += c.wrapped(
                x,
                y,
                w,
                &crate::i18n::stress_sw_renderer_warn(&g.renderer),
                11.5,
                FontRole::UiBold,
                pal.warn_fg,
            ) + c.s(6);
        }
        if let Some(e) = &g.error {
            let gpu_lbl = crate::i18n::tr("GPU");
            y += c.wrapped(x, y, w, &format!("{gpu_lbl}: {e}"), 11.5, FontRole::UiBold, pal.bad_fg) + c.s(6);
        }
    }
    for n in snap.map(|s| s.notes.as_slice()).unwrap_or(&[]) {
        let n_tr = crate::i18n::stress_note_tr(n);
        y += c.wrapped(x, y, w, &n_tr, 11.0, FontRole::UiRegular, pal.tok.muted) + c.s(4);
    }
    y - y0
}

/// Temperature + load history (last ~2 minutes), with the thermal cutoff as a dashed line.
fn sparkline(c: &mut Ctx, snap: Option<&StressSnapshot>, kind: StressKind, x: i32, y: i32, w: i32) -> i32 {
    let pal = *c.pal;
    let h = c.s(110);
    let head = c.line_h(11.0, FontRole::UiBold);
    let temp_col = mix_rgb(pal.tok.warning, pal.tok.danger, 0.35);
    let load_col = pal.tok.accent;
    let tlabel = if kind == StressKind::Gpu {
        crate::i18n::tr("GPU temperature (°C)")
    } else {
        crate::i18n::tr("CPU temperature (°C)")
    };
    let llabel = if kind == StressKind::Gpu {
        crate::i18n::tr("GPU load (%)")
    } else {
        crate::i18n::tr("CPU load (%)")
    };
    let sw = c.s(10);
    if c.vis(y, head) {
        c.surf.fill_rect(x, y + (head - sw) / 2, sw, sw, temp_col);
    }
    let tw = c.text_w(tlabel, 11.0, FontRole::UiBold);
    c.label(x + sw + c.s(6), y, x + w, tlabel, 11.0, FontRole::UiBold, pal.tok.text);
    let lx = x + sw + c.s(6) + tw + c.s(18);
    if c.vis(y, head) {
        c.surf.fill_rect(lx, y + (head - sw) / 2, sw, sw, load_col);
    }
    c.label(lx + sw + c.s(6), y, x + w, llabel, 11.0, FontRole::UiBold, pal.tok.text);
    let gy = y + head + c.s(6);
    c.rrect(x, gy, w, h, pal.tok.r_tile, pal.tok.card2, Some(pal.tok.border));
    if !c.vis(gy, h) {
        return head + c.s(6) + h;
    }
    let pad = c.s(8);
    let (px0, py0, pw, ph) = (x + pad, gy + pad, w - pad * 2, h - pad * 2);
    // Grid lines at 25 / 50 / 75 %.
    for k in 1..4 {
        let ly = py0 + ph * k / 4;
        c.surf.fill_rect(px0, ly, pw, c.s(1).max(1), mix_rgb(pal.tok.card2, pal.tok.border, 0.6));
    }
    const T_MIN: f32 = 20.0;
    const T_MAX: f32 = 110.0;
    let map_t = |t: f32| py0 as f32 + ph as f32 * (1.0 - ((t - T_MIN) / (T_MAX - T_MIN)).clamp(0.0, 1.0));
    let map_l = |l: f32| py0 as f32 + ph as f32 * (1.0 - (l / 100.0).clamp(0.0, 1.0));
    if let Some(s) = snap {
        let cutoff = if kind == StressKind::Gpu { s.gpu_cutoff_c } else { s.cpu_cutoff_c };
        let cy = map_t(cutoff).round() as i32;
        let dash = c.s(6);
        let mut dx = px0;
        while dx < px0 + pw {
            c.surf.fill_rect(dx, cy, dash.min(px0 + pw - dx), c.s(1).max(1), pal.tok.danger);
            dx += dash * 2;
        }
        let cut_lbl = crate::i18n::stress_sparkline_cutoff(cutoff);
        let cw = c.text_w(&cut_lbl, 10.0, FontRole::UiRegular);
        let lh10 = c.line_h(10.0, FontRole::UiRegular);
        c.label(px0 + pw - cw - c.s(4), (cy - lh10 - c.s(1)).max(py0), px0 + pw, &cut_lbl, 10.0, FontRole::UiRegular, pal.bad_fg);

        let hist = &s.history;
        let n = hist.len();
        if n >= 2 {
            // The visible samples always span the full width (the window slides once full).
            let start = n.saturating_sub(stress::HISTORY_LEN);
            let span = ((n - start - 1) as f32).max(1.0);
            let xs = |i: usize| px0 as f32 + pw as f32 * ((i - start) as f32 / span);
            let thick = (1.6 * c.scale).max(1.5);
            let mut series = |pick: &dyn Fn(&stress::Sample) -> Option<f32>, map: &dyn Fn(f32) -> f32, col: Rgb| {
                let mut prev: Option<(f32, f32)> = None;
                for (i, smp) in hist.iter().enumerate().skip(start) {
                    match pick(smp) {
                        Some(v) => {
                            let p = (xs(i), map(v));
                            if let Some(q) = prev {
                                draw_line_aa(c.surf, q.0, q.1, p.0, p.1, thick, col);
                            }
                            prev = Some(p);
                        }
                        None => prev = None,
                    }
                }
            };
            series(&|smp: &stress::Sample| smp.load_pct, &map_l, load_col);
            series(&|smp: &stress::Sample| smp.temp_c, &map_t, temp_col);
        }
    } else {
        let msg = crate::i18n::tr("History appears here while a test runs.");
        let mw = c.text_w(msg, 11.5, FontRole::UiRegular);
        c.label_mid(px0 + (pw - mw) / 2, py0, ph, px0 + pw, msg, 11.5, FontRole::UiRegular, pal.tok.muted);
    }
    head + c.s(6) + h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouseup_controls_and_option_clicks() {
        let mut st = StressUi::new(true);
        assert!(is_mouseup_hit(HitId::StressStartStop));
        assert!(!is_mouseup_hit(HitId::RunAllChecks));
        assert!(!st.click(HitId::StressMode(1)));
        assert_eq!(st.kind, StressKind::Ram);
        st.click(HitId::StressOpt(2));
        assert_eq!(st.ram_pct, 75);
        st.click(HitId::StressMode(3));
        st.click(HitId::StressOpt(1));
        assert_eq!(st.gpu_cutoff, 95.0);
        st.click(HitId::StressDur(4));
        assert_eq!(st.config().duration, None);
        st.click(HitId::StressMode(0));
        st.click(HitId::StressOpt(1));
        assert_eq!(st.cores, CoreSel::Half);
        assert!(st.click(HitId::StressStartStop), "idle Start asks to start");
        assert_eq!(fmt_mmss(83.4), "01:23");
        assert_eq!(fmt_mmss(3725.0), "1:02:05");
        assert_eq!(short_pattern("Alternating Checkerboard"), "Checkerboard");
    }

    #[test]
    fn running_test_locks_options_and_stop_tears_down() {
        let _g = crate::tests_env_lock();
        let mut st = StressUi::new(true);
        st.cores = CoreSel::Single;
        st.dur_idx = 4;
        st.start(None);
        assert!(st.running(), "{:?}", st.message);
        // Options are locked while running.
        st.click(HitId::StressMode(1));
        assert_eq!(st.kind, StressKind::Cpu);
        // STOP asks the supervisor to stop; tick() joins once it reports the end.
        assert!(!st.click(HitId::StressStartStop));
        let t0 = Instant::now();
        while st.running() && t0.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
            st.tick();
        }
        assert!(!st.running());
        let s = st.snap.as_ref().unwrap();
        assert!(s.finished);
        assert_eq!(s.stop_reason.as_deref(), Some("Stopped by user"));
        assert_eq!(st.nav_severity(), CheckSeverity::Pass);
        // shutdown() is a no-op when idle, and joins synchronously when running.
        st.start(None);
        st.shutdown("Stopped: window closed");
        assert!(!st.running());
        assert_eq!(
            st.snap.as_ref().unwrap().stop_reason.as_deref(),
            Some("Stopped: window closed")
        );
    }
}
