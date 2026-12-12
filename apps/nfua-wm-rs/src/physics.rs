//! Spring-mass window motion: snap, maximize, restore and keyboard tiling glide instead of jumping.
//!
//! Every animated value is a damped harmonic oscillator `a = -k (x - target) - c v`, stepped with its
//! exact closed-form solution, so any frame time (a 4000 Hz tick or a 250 ms stall) gives the same curve
//! and nothing can ever blow up. A window is one [`RectSpring`] (x, y, w, h) plus an optional appear
//! spring (scale and fade of the open pop-in, only drawn for windows the WM already composites).
//!
//! The world is only stepped while something moves: the moment every axis of a window is within half a
//! pixel of its target and slower than 4 px/s it is put exactly on its integer target and leaves the
//! active set. With nothing active [`PhysicsWorld::next_frame`] is `None` and the main loop sleeps in
//! `poll(2)` without a timer, exactly as without physics. With the setting `off` nothing is ever added.
//!
//! Every body is paced by the refresh period of the output it is shown on (a window on a 60 Hz
//! monitor glides at 60 Hz while one on a 1024 Hz monitor glides at 1024 Hz); bodies with the same
//! period share one cadence, so mixed outputs never add wake-ups per window.
//!
//! Stepping allocates nothing: bodies live in one vector that keeps its capacity, settled windows are
//! reported through a caller-owned buffer.

use crate::geom::Rect;
use crate::wm::MOVE_PACE_MIN;
use nfua_common_rs::display_hz;
use std::time::{Duration, Instant};

/// The `window_physics` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PhysicsMode {
    /// Instant placement, no animation at all (the default).
    #[default]
    Off,
    /// Crisp springs: (just under) critically damped, no wobble, a visible ~240 ms glide.
    Springs,
    /// Elastic: underdamped, a lively ~6 % overshoot (~320 ms) and momentum carry with edge bounce.
    Elastic,
}

impl PhysicsMode {
    /// `springs`, `elastic`, a few spoken aliases; anything else (and `off`) is [`Self::Off`].
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "springs" | "spring" | "crisp" | "crisp_springs" | "crisp-springs" => Self::Springs,
            "elastic" | "elastic_physics" | "elastic-physics" | "bouncy" => Self::Elastic,
            _ => Self::Off,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Springs => "springs",
            Self::Elastic => "elastic",
        }
    }

    /// Spring constants of the geometry springs; `None` = no animation.
    pub fn params(self) -> Option<SpringParams> {
        match self {
            Self::Off => None,
            Self::Springs => Some(SpringParams::CRISP),
            Self::Elastic => Some(SpringParams::ELASTIC),
        }
    }
}

/// Natural frequency `omega` (rad/s) and damping ratio `zeta` of a unit-mass spring:
/// `k = omega^2`, `c = 2 zeta omega`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringParams {
    pub omega: f64,
    pub zeta: f64,
}

impl SpringParams {
    /// Just under critical damping: a silky glide whose overshoot (~2e-7 of the travel) never
    /// reaches a pixel, so it reads as no wobble at all.
    pub const CRISP: Self = Self { omega: 18.0, zeta: 0.98 };
    /// Underdamped: about 6 % overshoot, one soft bounce, then still.
    pub const ELASTIC: Self = Self { omega: 16.5, zeta: 0.66 };
    /// The open pop-in (scale and fade), ~150 ms.
    pub const APPEAR: Self = Self { omega: 34.0, zeta: 1.0 };

    pub fn stiffness(self) -> f64 {
        self.omega * self.omega
    }

    pub fn damping(self) -> f64 {
        2.0 * self.zeta * self.omega
    }
}

/// Distance to the target below which an axis may come to rest (px).
pub const REST_DISTANCE: f64 = 0.5;
/// Speed below which an axis may come to rest (px/s).
pub const REST_SPEED: f64 = 4.0;
/// No axis ever moves faster than this (px/s): a wild throw or a bad sample cannot fling a window away.
pub const MAX_SPEED: f64 = 12_000.0;
/// Longest time one step covers. The solution is exact for any step; this only keeps a window that
/// was frozen for seconds (a stopped process) from finishing the motion on a stale clock.
pub const MAX_STEP: Duration = Duration::from_millis(250);
/// Frame pace while something moves (160 Hz) until a display period is set.
pub const FRAME: Duration = Duration::from_micros(6_250);
/// Slowest frame pace: displays slower than 60 Hz still step the motion at 60 Hz (keeps the curve
/// smooth on 24/30 Hz TVs).
pub const SLOWEST_FRAME: Duration = Duration::from_nanos(16_666_667);
/// Hard safety ceiling on a single animated motion so a misbehaving target/bound pair can never spin forever.
pub const MAX_GLIDE_DURATION: Duration = Duration::from_secs(4);

fn sanitize_finite(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

/// One damped axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring1D {
    pub x: f64,
    pub v: f64,
    pub target: f64,
}

impl Spring1D {
    pub fn new(x: f64, target: f64) -> Self {
        Self { x, v: 0.0, target }
    }

    /// Advance by `dt` seconds with the exact solution of `y'' + 2 zeta omega y' + omega^2 y = 0`,
    /// `y = x - target`. Unconditionally stable: the displacement can only shrink in energy.
    pub fn step(&mut self, p: SpringParams, dt: f64) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        if !self.x.is_finite() || !self.target.is_finite() {
            self.target = sanitize_finite(self.target);
            self.settle();
            return;
        }
        let (w, z) = (p.omega.max(1e-3), p.zeta.max(0.0));
        let y0 = self.x - self.target;
        let v0 = sanitize_finite(self.v).clamp(-MAX_SPEED, MAX_SPEED);
        let (y, v) = if (z - 1.0).abs() < 1e-6 {
            let e = (-w * dt).exp();
            let b = v0 + w * y0;
            ((y0 + b * dt) * e, (v0 - w * b * dt) * e)
        } else if z < 1.0 {
            let wd = w * (1.0 - z * z).sqrt();
            let e = (-z * w * dt).exp();
            let (s, c) = (wd * dt).sin_cos();
            let y = e * (y0 * c + (v0 + z * w * y0) / wd * s);
            let v = e * (v0 * c - (z * w * v0 + w * w * y0) / wd * s);
            (y, v)
        } else {
            let r = (z * z - 1.0).sqrt();
            let (r1, r2) = (-w * (z - r), -w * (z + r));
            let c2 = (v0 - r1 * y0) / (r2 - r1);
            let c1 = y0 - c2;
            let (e1, e2) = ((r1 * dt).exp(), (r2 * dt).exp());
            (c1 * e1 + c2 * e2, c1 * r1 * e1 + c2 * r2 * e2)
        };
        if !y.is_finite() || !v.is_finite() {
            self.settle();
            return;
        }
        self.x = self.target + y;
        self.v = sanitize_finite(v).clamp(-MAX_SPEED, MAX_SPEED);
    }

    /// Close enough and slow enough to stop.
    pub fn at_rest(&self, distance: f64, speed: f64) -> bool {
        (self.x - self.target).abs() < distance && self.v.abs() < speed
    }

    /// Put it exactly on the target, still.
    pub fn settle(&mut self) {
        self.x = self.target;
        self.v = 0.0;
    }
}

/// A position: two axes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring2D {
    pub x: Spring1D,
    pub y: Spring1D,
}

impl Spring2D {
    pub fn new(from: (f64, f64), to: (f64, f64)) -> Self {
        Self { x: Spring1D::new(from.0, to.0), y: Spring1D::new(from.1, to.1) }
    }

    pub fn step(&mut self, p: SpringParams, dt: f64) {
        self.x.step(p, dt);
        self.y.step(p, dt);
    }

    pub fn at_rest(&self) -> bool {
        self.x.at_rest(REST_DISTANCE, REST_SPEED) && self.y.at_rest(REST_DISTANCE, REST_SPEED)
    }
}

/// An outer frame rectangle: position and size springs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectSpring {
    pub pos: Spring2D,
    pub size: Spring2D,
}

impl RectSpring {
    pub fn new(from: Rect, to: Rect) -> Self {
        let f = |r: Rect| ((f64::from(r.x), f64::from(r.y)), (f64::from(r.w), f64::from(r.h)));
        let ((fp, fs), (tp, ts)) = (f(from), f(to));
        Self { pos: Spring2D::new(fp, tp), size: Spring2D::new(fs, ts) }
    }

    pub fn step(&mut self, p: SpringParams, dt: f64) {
        self.pos.step(p, dt);
        self.size.step(p, dt);
    }

    pub fn at_rest(&self) -> bool {
        self.pos.at_rest() && self.size.at_rest()
    }

    pub fn settle(&mut self) {
        for a in self.axes_mut() {
            a.settle();
        }
    }

    pub fn retarget(&mut self, to: Rect) {
        self.pos.x.target = f64::from(to.x);
        self.pos.y.target = f64::from(to.y);
        self.size.x.target = f64::from(to.w);
        self.size.y.target = f64::from(to.h);
    }

    /// Where it is now, on whole pixels (sizes at least 1). The edges are rounded, not the sizes, so a
    /// frame held at a workarea edge never shows one pixel past it.
    pub fn current(&self) -> Rect {
        let r = |v: f64| v.round().clamp(-1e6, 1e6) as i32;
        let (x, y) = (r(self.pos.x.x), r(self.pos.y.x));
        let (right, bottom) = (r(self.pos.x.x + self.size.x.x), r(self.pos.y.x + self.size.y.x));
        Rect::new(x, y, (right - x).max(1), (bottom - y).max(1))
    }

    pub fn target(&self) -> Rect {
        let r = |v: f64| v.round() as i32;
        Rect::new(r(self.pos.x.target), r(self.pos.y.target), r(self.size.x.target), r(self.size.y.target))
    }

    fn axes_mut(&mut self) -> [&mut Spring1D; 4] {
        [&mut self.pos.x, &mut self.pos.y, &mut self.size.x, &mut self.size.y]
    }
}

/// Share of the speed a window keeps when it bounces off a workarea edge.
pub const BOUNCE_RESTITUTION: f64 = 0.35;

/// Keep an axis that was inside its range before the step (`was`) inside its range now (`now`): it
/// bounces back softly instead of passing it. Never bounces against a wall that separates the body
/// from its steady-state target (`target_range`).
fn bounce(a: &mut Spring1D, before: f64, was: (f64, f64), now: (f64, f64), target_range: (f64, f64)) {
    let (lo, hi) = now;
    if !a.target.is_finite() || a.target < target_range.0 || a.target > target_range.1 {
        return; // target is outside bounds: bouncing would trap and spin the window forever
    }
    if lo > hi || was.0 > was.1 || before < was.0 - 0.5 || before > was.1 + 0.5 {
        return; // started outside (or no room): never pulled in with a jump
    }
    if a.x < lo {
        a.x = lo;
        a.v = sanitize_finite(a.v).abs() * BOUNCE_RESTITUTION;
    } else if a.x > hi {
        a.x = hi;
        a.v = -sanitize_finite(a.v).abs() * BOUNCE_RESTITUTION;
    }
}

/// One animated window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Body {
    pub id: u32,
    pub rect: RectSpring,
    /// Open pop-in progress, 0 = invisible and small, 1 = shown at full size.
    pub appear: Option<Spring1D>,
    /// The workarea the frame stays inside once it is in it (soft edge bounce).
    pub bounds: Option<Rect>,
    /// When this motion started, used to enforce [`MAX_GLIDE_DURATION`].
    pub started_at: Instant,
    /// Frame pace of this body (the period of the output it is on); `None` = the world's pace.
    pub frame: Option<Duration>,
    /// Cadence grid: when this body's previous frame was due (late wake-ups never add up).
    pub grid: Instant,
    /// The instant the body's state is exact for (the time of its last step).
    pub sim: Instant,
}

impl Body {
    fn step(&mut self, p: SpringParams, dt: f64) {
        let before = self.rect;
        self.rect.step(p, dt);
        if let Some(b) = self.bounds {
            let (bx, by, bw, bh) = (f64::from(b.x), f64::from(b.y), f64::from(b.w), f64::from(b.h));
            // Sizes first (never larger than the workarea), then the edges: a frame that grows and
            // moves at once is held at the edge it would pass, it grows away from it.
            bounce(&mut self.rect.size.x, before.size.x.x, (1.0, bw), (1.0, bw), (1.0, bw));
            bounce(&mut self.rect.size.y, before.size.y.x, (1.0, bh), (1.0, bh), (1.0, bh));
            let (w0, h0) = (before.size.x.x, before.size.y.x);
            let (w, h) = (self.rect.size.x.x, self.rect.size.y.x);
            let (tw, th) = (self.rect.size.x.target, self.rect.size.y.target);
            bounce(&mut self.rect.pos.x, before.pos.x.x, (bx, bx + bw - w0), (bx, bx + bw - w), (bx, bx + bw - tw));
            bounce(&mut self.rect.pos.y, before.pos.y.x, (by, by + bh - h0), (by, by + bh - h), (by, by + bh - th));
        }
        if let Some(a) = self.appear.as_mut() {
            a.step(SpringParams::APPEAR, dt);
        }
    }

    fn at_rest(&self) -> bool {
        self.rect.at_rest() && self.appear.is_none_or(|a| a.at_rest(APPEAR_REST, APPEAR_REST * 8.0))
    }

    fn settle(&mut self) {
        self.rect.settle();
        if let Some(a) = self.appear.as_mut() {
            a.settle();
        }
    }

    /// Scale and opacity of the pop-in, `(1, 1)` when there is none.
    pub fn appearance(&self) -> Appearance {
        self.appear.map_or(Appearance::SHOWN, |a| Appearance::at(a.x))
    }
}

/// Rest threshold of the appear progress (one 8-bit alpha step).
const APPEAR_REST: f64 = 1.0 / 255.0;

/// How a composited window is drawn during its pop-in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Appearance {
    pub scale: f32,
    pub alpha: f32,
}

impl Appearance {
    pub const SHOWN: Self = Self { scale: 1.0, alpha: 1.0 };
    /// Scale at the very start of the pop-in.
    pub const FROM_SCALE: f32 = 0.94;

    /// At progress `t` (0 = start, 1 = shown); overshoot of the progress is cut off.
    pub fn at(t: f64) -> Self {
        let t = t.clamp(0.0, 1.0) as f32;
        Self { scale: Self::FROM_SCALE + (1.0 - Self::FROM_SCALE) * t, alpha: t }
    }

    pub fn is_shown(self) -> bool {
        self == Self::SHOWN
    }
}

/// A frame period usable for pacing: within the display sanity bounds, at most [`SLOWEST_FRAME`]
/// and never faster than [`MOVE_PACE_MIN`] (one `ConfigureWindow` per 125 us at most).
fn usable_frame(period: Duration) -> Option<Duration> {
    let ns = u64::try_from(period.as_nanos()).unwrap_or(u64::MAX);
    display_hz::sane_period_ns(ns).then(|| period.clamp(MOVE_PACE_MIN, SLOWEST_FRAME))
}

/// All windows in motion.
#[derive(Debug, Clone, Default)]
pub struct PhysicsWorld {
    mode: PhysicsMode,
    bodies: Vec<Body>,
    /// Frame pace of bodies without their own (the fastest output).
    frame: Option<Duration>,
    /// Bodies moved by the last [`Self::step`] and still in motion (reused, never shrinks).
    stepped: Vec<u32>,
}

impl PhysicsWorld {
    pub fn new(mode: PhysicsMode) -> Self {
        Self { mode, ..Self::default() }
    }

    pub fn mode(&self) -> PhysicsMode {
        self.mode
    }

    /// Change the setting. Going `off` ends every motion at once: the returned windows have to be put
    /// on their targets now (they are no longer in the world).
    pub fn set_mode(&mut self, mode: PhysicsMode, ended: &mut Vec<u32>) {
        self.mode = mode;
        if mode == PhysicsMode::Off {
            ended.extend(self.bodies.iter().map(|b| b.id));
            self.bodies.clear();
            self.stepped.clear();
        }
    }

    pub fn enabled(&self) -> bool {
        self.mode != PhysicsMode::Off
    }

    /// Something moves: the main loop needs [`Self::next_frame`].
    pub fn is_active(&self) -> bool {
        !self.bodies.is_empty()
    }

    pub fn len(&self) -> usize {
        self.bodies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bodies.is_empty()
    }

    pub fn contains(&self, id: u32) -> bool {
        self.bodies.iter().any(|b| b.id == id)
    }

    pub fn body(&self, id: u32) -> Option<&Body> {
        self.bodies.iter().find(|b| b.id == id)
    }

    fn body_mut(&mut self, id: u32) -> Option<&mut Body> {
        self.bodies.iter_mut().find(|b| b.id == id)
    }

    /// Default frame pace (160 Hz unless set).
    pub fn frame(&self) -> Duration {
        self.frame.unwrap_or(FRAME)
    }

    fn frame_of(&self, b: &Body) -> Duration {
        b.frame.unwrap_or_else(|| self.frame())
    }

    /// Pace the frames to a display refresh period. Slower than 60 Hz still steps at 60 Hz, faster than
    /// 8000 Hz at 8000 Hz (corrupt periods outside the display sanity bounds fall back to [`FRAME`]).
    pub fn set_frame_period(&mut self, period: Duration) {
        self.frame = usable_frame(period);
    }

    /// Hz convenience (tests, settings): the exact rounded period of `hz`.
    pub fn set_refresh_hz(&mut self, hz: f64) {
        match display_hz::period_from_hz(hz) {
            Some(p) => self.set_frame_period(p),
            None => self.frame = None,
        }
    }

    /// Pace body `id` by `period` (the output it is shown on). A body joins the cadence of another
    /// with the same pace, so windows on one output share every wake-up.
    pub fn set_body_period(&mut self, id: u32, period: Duration) {
        let want = usable_frame(period);
        let Some(i) = self.bodies.iter().position(|b| b.id == id) else { return };
        if self.bodies[i].frame == want {
            return;
        }
        let effective = want.unwrap_or_else(|| self.frame());
        let peer = self
            .bodies
            .iter()
            .find(|o| o.id != id && self.frame_of(o) == effective)
            .map(|o| o.grid);
        let b = &mut self.bodies[i];
        b.frame = want;
        if let Some(grid) = peer {
            b.grid = grid;
        }
    }

    /// Shortest frame pace among the bodies in motion; `None` while nothing moves.
    pub fn min_frame(&self) -> Option<Duration> {
        self.bodies.iter().map(|b| self.frame_of(b)).min()
    }

    /// When the next frame is due; `None` while nothing moves (no timer at all).
    pub fn next_frame(&self) -> Option<Instant> {
        self.bodies.iter().map(|b| b.grid + self.frame_of(b)).min()
    }

    /// Bodies the last [`Self::step`] moved that are still in motion.
    pub fn stepped(&self) -> &[u32] {
        &self.stepped
    }

    /// Glide window `id` from `from` to `to`. A window already in motion keeps where it is and how fast
    /// it goes (only its target changes), so a new hotkey mid-flight never jumps. `velocity` (px/s)
    /// replaces the position speed (a throw). False with the setting `off` or nothing to do.
    pub fn animate(&mut self, id: u32, from: Rect, to: Rect, velocity: Option<(f64, f64)>, now: Instant) -> bool {
        if !self.enabled() {
            return false;
        }
        let clamp_vel = |(vx, vy): (f64, f64)| {
            (sanitize_finite(vx).clamp(-MAX_SPEED, MAX_SPEED), sanitize_finite(vy).clamp(-MAX_SPEED, MAX_SPEED))
        };
        let velocity = velocity.map(clamp_vel);
        if let Some(b) = self.body_mut(id) {
            b.rect.retarget(to);
            if let Some((vx, vy)) = velocity {
                (b.rect.pos.x.v, b.rect.pos.y.v) = (vx, vy);
            }
            return true;
        }
        let moving = velocity.is_some_and(|(vx, vy)| vx.abs() >= REST_SPEED || vy.abs() >= REST_SPEED);
        if from == to && !moving {
            return false;
        }
        let mut rect = RectSpring::new(from, to);
        if let Some((vx, vy)) = velocity {
            rect.pos.x.v = vx;
            rect.pos.y.v = vy;
        }
        let grid = self.join_grid(now);
        self.bodies.push(Body { id, rect, appear: None, bounds: None, started_at: now, frame: None, grid, sim: now });
        true
    }

    /// Start the open pop-in of `id` (shown at `at`). False with the setting `off`.
    pub fn appear(&mut self, id: u32, at: Rect, now: Instant) -> bool {
        if !self.enabled() {
            return false;
        }
        let spring = Spring1D::new(0.0, 1.0);
        if let Some(b) = self.body_mut(id) {
            b.appear = Some(spring);
            return true;
        }
        let grid = self.join_grid(now);
        self.bodies.push(Body {
            id,
            rect: RectSpring::new(at, at),
            appear: Some(spring),
            bounds: None,
            started_at: now,
            frame: None,
            grid,
            sim: now,
        });
        true
    }

    /// Keep window `id` inside `area` once it is in it.
    pub fn set_bounds(&mut self, id: u32, area: Option<Rect>) {
        if let Some(b) = self.body_mut(id) {
            b.bounds = area;
        }
    }

    /// Drop edge-bounce bounds on all active bodies (for example when monitor layout changes).
    pub fn clear_bounds(&mut self) {
        for b in &mut self.bodies {
            b.bounds = None;
        }
    }

    /// Put a window that only fades in (its frame is still) straight at `at`, still: a client moving
    /// its own window during the pop-in is never animated.
    pub fn place(&mut self, id: u32, at: Rect) {
        if let Some(b) = self.body_mut(id) {
            b.rect = RectSpring::new(at, at);
        }
    }

    /// Whether window `id` is only fading in (no frame motion).
    pub fn only_appearing(&self, id: u32) -> bool {
        self.body(id).is_some_and(|b| b.appear.is_some() && b.rect.at_rest())
    }

    /// A new target for a window in motion; false when it is not moving.
    pub fn retarget(&mut self, id: u32, to: Rect) -> bool {
        self.body_mut(id).map(|b| b.rect.retarget(to)).is_some()
    }

    /// Where window `id` is shown now, if it moves.
    pub fn current(&self, id: u32) -> Option<Rect> {
        self.body(id).map(|b| b.rect.current())
    }

    /// Stop window `id` where it is now (grabbed by the user, closed, made fullscreen).
    pub fn cancel(&mut self, id: u32) -> Option<Rect> {
        let at = self.bodies.iter().position(|b| b.id == id)?;
        Some(self.bodies.swap_remove(at).rect.current())
    }

    /// Cadence grid for a body that starts at `now`: the one of a body already in motion at the
    /// default pace (shared wake-ups), else `now`.
    fn join_grid(&self, now: Instant) -> Instant {
        let frame = self.frame();
        self.bodies.iter().find(|b| self.frame_of(b) == frame).map_or(now, |b| b.grid)
    }

    /// Advance every body whose frame is due to `now` (a body due within an eighth of its frame
    /// rides along, so outputs with close cadences share a wake-up). Windows that came to rest are put
    /// exactly on their target, leave the world and are added to `settled`; the others that moved are
    /// listed in [`Self::stepped`]. Nothing is allocated.
    pub fn step(&mut self, now: Instant, settled: &mut Vec<u32>) {
        self.stepped.clear();
        let Some(p) = self.mode.params() else {
            settled.extend(self.bodies.iter().map(|b| b.id));
            self.bodies.clear();
            return;
        };
        let default = self.frame();
        for b in &mut self.bodies {
            let frame = b.frame.unwrap_or(default);
            let due = b.grid + frame;
            if due > now + frame / 8 {
                continue;
            }
            let dt = now.saturating_duration_since(b.sim).min(MAX_STEP);
            b.sim = b.sim.max(now);
            // Phase-locked: a late wake-up does not shift the cadence, a very late one restarts it.
            b.grid = if due <= now { now.checked_sub(frame).map_or(due, |back| due.max(back)) } else { due };
            b.step(p, dt.as_secs_f64());
            let expired = now.saturating_duration_since(b.started_at) >= MAX_GLIDE_DURATION;
            if expired || b.at_rest() {
                b.settle();
                settled.push(b.id);
            } else {
                self.stepped.push(b.id);
            }
        }
        // Settled bodies sit exactly on their target with zero speed, so they are the ones at rest.
        self.bodies.retain(|b| !b.at_rest());
    }
}

// -------------------------------------------------------------------------------------------------
// Throws
// -------------------------------------------------------------------------------------------------

/// How far back the release speed of a drag is measured.
pub const THROW_WINDOW: Duration = Duration::from_millis(60);
/// A pointer that stood still this long before the release throws nothing.
pub const THROW_STILL: Duration = Duration::from_millis(45);
/// Fastest throw (px/s).
pub const MAX_THROW: f64 = 6_000.0;
/// Slowest throw that glides at all (px/s).
pub const MIN_THROW: f64 = 300.0;
/// Time constant of the friction on a free throw: a throw at `v` glides `v * GLIDE_TAU` px.
pub const GLIDE_TAU: f64 = 0.09;

/// Pointer samples kept: the whole [`THROW_WINDOW`] of an 8000 Hz mouse (480) fits.
const SAMPLES: usize = 512;

/// Pointer speed at the end of a drag, from the samples of the last [`THROW_WINDOW`].
///
/// The ring is boxed (16 KiB) and reused: it is allocated once with the WM, never per drag.
#[derive(Debug, Clone)]
pub struct DragVelocity {
    samples: Box<[(f64, f64, Option<Instant>); SAMPLES]>,
    next: usize,
    x11_anchor: Option<(u32, Instant)>,
    last_at: Option<Instant>,
    release_at: Option<Instant>,
}

impl Default for DragVelocity {
    fn default() -> Self {
        Self {
            samples: Box::new([(0.0, 0.0, None); SAMPLES]),
            next: 0,
            x11_anchor: None,
            last_at: None,
            release_at: None,
        }
    }
}

impl DragVelocity {
    /// Forget every sample (in place: no allocation).
    pub fn clear(&mut self) {
        self.samples.fill((0.0, 0.0, None));
        self.next = 0;
        self.x11_anchor = None;
        self.last_at = None;
        self.release_at = None;
    }

    pub fn used_x11(&self) -> bool {
        self.x11_anchor.is_some()
    }

    pub fn push(&mut self, x: i32, y: i32, at: Instant) {
        self.samples[self.next] = (f64::from(x), f64::from(y), Some(at));
        self.next = (self.next + 1) % SAMPLES;
        self.last_at = Some(match self.last_at {
            Some(prev) => prev.max(at),
            None => at,
        });
    }

    fn resolve_x11(&mut self, time_ms: u32, wall_now: Instant) -> Instant {
        if time_ms == 0 {
            return wall_now;
        }
        if let Some((t0, w0)) = self.x11_anchor {
            let delta = time_ms.wrapping_sub(t0);
            if delta <= 60_000 {
                return w0 + Duration::from_millis(u64::from(delta));
            }
        }
        self.x11_anchor = Some((time_ms, wall_now));
        wall_now
    }

    /// Record a pointer sample using the X11 server event timestamp (preserving burst spacing
    /// even when multiple `MotionNotify` events drain together).
    pub fn push_x11(&mut self, x: i32, y: i32, time_ms: u32, wall_now: Instant) {
        let mut at = self.resolve_x11(time_ms, wall_now);
        if let Some(prev) = self.last_at {
            if at <= prev {
                at = if wall_now > prev { wall_now } else { prev + Duration::from_micros(250) };
            }
        }
        self.push(x, y, at);
    }

    /// Map a `ButtonRelease` X11 server timestamp onto the same timebase for stillness checks.
    pub fn note_release_x11(&mut self, time_ms: u32, wall_now: Instant) {
        let mapped = self.resolve_x11(time_ms, wall_now);
        self.release_at = Some(mapped);
    }

    /// Velocity evaluated at the recorded X11 release timestamp (or `wall_now` if none).
    pub fn release_velocity(&self, wall_now: Instant) -> (f64, f64) {
        let at = match (self.release_at, self.last_at) {
            (Some(r), Some(l)) if r < l && self.x11_anchor.is_some() => l,
            (Some(r), _) => r,
            (None, _) => wall_now,
        };
        self.velocity(at)
    }

    /// Least-squares speed (px/s) over the samples of the last [`THROW_WINDOW`] before `now`, at most
    /// [`MAX_THROW`]. Zero with fewer than two samples or a pointer that stopped before the release.
    pub fn velocity(&self, now: Instant) -> (f64, f64) {
        let newest = self.samples.iter().filter_map(|s| s.2).max();
        let Some(newest) = newest.filter(|t| now.saturating_duration_since(*t) <= THROW_STILL) else {
            return (0.0, 0.0);
        };
        let (mut n, mut st, mut sx, mut sy, mut stt, mut stx, mut sty) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for &(x, y, at) in self.samples.iter() {
            let Some(at) = at else { continue };
            let age = newest.saturating_duration_since(at);
            if age > THROW_WINDOW || at > newest {
                continue;
            }
            let t = -age.as_secs_f64();
            n += 1.0;
            st += t;
            sx += x;
            sy += y;
            stt += t * t;
            stx += t * x;
            sty += t * y;
        }
        let den = n * stt - st * st;
        if n < 2.0 || den <= 1e-12 {
            return (0.0, 0.0);
        }
        let (vx, vy) = ((n * stx - st * sx) / den, (n * sty - st * sy) / den);
        let speed = vx.hypot(vy);
        if !speed.is_finite() {
            return (0.0, 0.0);
        }
        let k = if speed > MAX_THROW { MAX_THROW / speed } else { 1.0 };
        (vx * k, vy * k)
    }
}

/// Where a window thrown from `outer` at `velocity` comes to rest: carried `v * GLIDE_TAU` px by
/// friction, then kept fully inside `area` (or with its top left corner in it when it is larger).
pub fn glide_target(outer: Rect, velocity: (f64, f64), area: Rect) -> Rect {
    let carry = |v: f64| {
        let v = if v.is_finite() { v.clamp(-MAX_THROW, MAX_THROW) } else { 0.0 };
        (v * GLIDE_TAU).round() as i32
    };
    let (x, y) = (outer.x + carry(velocity.0), outer.y + carry(velocity.1));
    let fit = |p: i32, size: i32, lo: i32, len: i32| p.min(lo + len - size).max(lo);
    Rect { x: fit(x, outer.w, area.x, area.w), y: fit(y, outer.h, area.y, area.h), ..outer }
}

/// Free drag-release momentum: where a window flicked from `outer` at `velocity` comes to rest and
/// the speed it starts with, or `None` when there is no glide (too slow to count, or a mode with no
/// release momentum).
///
/// Only `elastic` carries a released window: the full [`GLIDE_TAU`] distance at the release speed,
/// bouncing softly off the workarea edges. `springs` and `off` leave a dropped window exactly where
/// the pointer let go of it: no carry and no pull back inside the workarea, so a window can be slid
/// partly off-screen or placed precisely. Snap, tile, maximize and restore still glide on springs.
pub fn flick(mode: PhysicsMode, outer: Rect, velocity: (f64, f64), area: Rect) -> Option<(Rect, (f64, f64))> {
    if !is_throw(velocity) {
        return None;
    }
    match mode {
        PhysicsMode::Off | PhysicsMode::Springs => None,
        PhysicsMode::Elastic => Some((glide_target(outer, velocity, area), velocity)),
    }
}

/// True when a release speed is worth a glide.
pub fn is_throw(velocity: (f64, f64)) -> bool {
    let speed = velocity.0.hypot(velocity.1);
    speed.is_finite() && speed >= MIN_THROW
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ: [f64; 8] = [60.0, 144.0, 160.0, 240.0, 360.0, 1024.0, 2000.0, 4000.0];

    /// Step `world` at `hz` (paced at that rate) until it is still or `limit` passed.
    fn run(world: &mut PhysicsWorld, start: Instant, hz: f64, limit: Duration) -> (Vec<Rect>, Instant) {
        let mut shown = Vec::new();
        let mut settled = Vec::new();
        world.set_refresh_hz(hz);
        let frame = world.frame();
        let mut now = start;
        while world.is_active() && now - start < limit {
            now += frame;
            world.step(now, &mut settled);
            if let Some(r) = world.current(1) {
                shown.push(r);
            }
        }
        (shown, now)
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect::new(x, y, w, h)
    }

    #[test]
    fn modes_parse_and_off_is_the_default() {
        assert_eq!(PhysicsMode::default(), PhysicsMode::Off);
        assert_eq!(PhysicsMode::parse("springs"), PhysicsMode::Springs);
        assert_eq!(PhysicsMode::parse(" Elastic "), PhysicsMode::Elastic);
        assert_eq!(PhysicsMode::parse("off"), PhysicsMode::Off);
        assert_eq!(PhysicsMode::parse("warp-speed"), PhysicsMode::Off);
        for m in [PhysicsMode::Off, PhysicsMode::Springs, PhysicsMode::Elastic] {
            assert_eq!(PhysicsMode::parse(m.name()), m);
        }
        assert!(PhysicsMode::Off.params().is_none());
        let crisp = PhysicsMode::Springs.params().unwrap();
        assert!((crisp.zeta - 0.98).abs() < 1e-9 && (crisp.omega - 18.0).abs() < 1e-9);
        let el = PhysicsMode::Elastic.params().unwrap();
        assert!((el.zeta - 0.66).abs() < 1e-9 && (el.omega - 16.5).abs() < 1e-9);
        assert!((crisp.stiffness() - 324.0).abs() < 1e-9 && (crisp.damping() - 35.28).abs() < 1e-9);
    }

    #[test]
    fn off_bypasses_physics_completely() {
        let mut w = PhysicsWorld::new(PhysicsMode::Off);
        let now = Instant::now();
        assert!(!w.animate(1, rect(0, 0, 100, 100), rect(500, 0, 900, 900), Some((3000.0, 0.0)), now));
        assert!(!w.appear(1, rect(0, 0, 100, 100), now));
        assert!(!w.is_active());
        assert_eq!(w.next_frame(), None);
    }

    #[test]
    fn closed_form_matches_the_differential_equation() {
        // Fine semi-implicit Euler against the exact step for all three damping regimes.
        for p in [SpringParams::CRISP, SpringParams::ELASTIC, SpringParams { omega: 20.0, zeta: 1.6 }] {
            let mut exact = Spring1D { x: 0.0, v: 900.0, target: 1000.0 };
            let mut euler = exact;
            for _ in 0..10 {
                exact.step(p, 0.02);
            }
            let h = 1e-6;
            for _ in 0..200_000 {
                let a = -p.stiffness() * (euler.x - euler.target) - p.damping() * euler.v;
                euler.v += a * h;
                euler.x += euler.v * h;
            }
            assert!((exact.x - euler.x).abs() < 0.05, "{p:?}: {} vs {}", exact.x, euler.x);
            assert!((exact.v - euler.v).abs() < 1.0, "{p:?}: {} vs {}", exact.v, euler.v);
        }
    }

    #[test]
    fn stable_at_every_refresh_rate_and_through_stalls() {
        for mode in [PhysicsMode::Springs, PhysicsMode::Elastic] {
            for hz in HZ {
                let mut w = PhysicsWorld::new(mode);
                let t0 = Instant::now();
                let (from, to) = (rect(100, 100, 800, 600), rect(0, 0, 1920, 1040));
                w.animate(1, from, to, Some((MAX_SPEED, -MAX_SPEED)), t0);
                let (shown, end) = run(&mut w, t0, hz, Duration::from_secs(3));
                assert!(!w.is_active(), "{mode:?} at {hz} Hz never settled");
                assert!(end - t0 < Duration::from_millis(900), "{mode:?} at {hz} Hz took {:?}", end - t0);
                for r in &shown {
                    assert!(r.x.abs() < 4000 && r.y.abs() < 4000 && r.w < 4000 && r.h < 4000, "{r:?}");
                }
            }
            // A 250 ms stall in the middle (and far longer ones) never overshoots wildly or diverges.
            let mut s = Spring1D { x: 0.0, v: 0.0, target: 1000.0 };
            for _ in 0..40 {
                s.step(mode.params().unwrap(), 0.25);
                assert!(s.x.is_finite() && s.v.is_finite());
                assert!(s.x > -1.0 && s.x < 1100.0, "{s:?}");
            }
            assert!(s.at_rest(REST_DISTANCE, REST_SPEED));
            let mut w = PhysicsWorld::new(mode);
            let t0 = Instant::now();
            w.animate(1, rect(0, 0, 10, 10), rect(3000, 0, 10, 10), None, t0);
            let mut settled = Vec::new();
            w.step(t0 + Duration::from_millis(250), &mut settled);
            let r = w.current(1).unwrap_or(rect(3000, 0, 10, 10));
            assert!(r.x > 0 && r.x <= 3200, "after one 250 ms stall: {r:?}");
            // Each later step covers at most MAX_STEP: four of them (1 s of motion) settle any mode.
            for s in [30, 31, 32] {
                w.step(t0 + Duration::from_secs(s), &mut settled);
            }
            assert!(!w.is_active() && settled == [1]);
        }
    }

    #[test]
    fn crisp_springs_converge_monotonically_onto_the_exact_integer_target() {
        for hz in HZ {
            let mut w = PhysicsWorld::new(PhysicsMode::Springs);
            let t0 = Instant::now();
            let to = rect(1920, 0, 1920, 2088);
            w.animate(1, rect(300, 400, 1200, 900), to, None, t0);
            assert!(w.is_active() && w.next_frame().is_some());
            let (shown, end) = run(&mut w, t0, hz, Duration::from_secs(2));
            assert!(!w.is_active(), "settled at {hz} Hz");
            assert_eq!(w.next_frame(), None, "no timer once still: 0 % idle CPU");
            assert!(end > t0);
            // Every edge moves monotonically, no overshoot anywhere.
            for pair in shown.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                assert!(b.x >= a.x && b.y <= a.y && b.right() >= a.right() && b.bottom() >= a.bottom(), "{a:?} -> {b:?}");
                assert!(b.x <= to.x && b.y >= to.y && b.right() <= to.right() && b.bottom() <= to.bottom(), "overshoot {b:?}");
            }
            // A glide the eye can follow, yet done fast: most of the way in ~240 ms, within 24 px of
            // a 1620 px travel in well under 400 ms.
            let frame = w.frame();
            let at = |px: i32| shown.iter().position(|r| (r.x - to.x).abs() <= px && (r.w - to.w).abs() <= px).unwrap();
            let t = |n: usize| frame * (n as u32 + 1);
            assert!(t(at(1620 / 10)) >= Duration::from_millis(120), "{hz} Hz: visible, not a jump");
            assert!(t(at(1620 / 10)) <= Duration::from_millis(260), "{hz} Hz: 90 % in ~240 ms");
            assert!(t(at(24)) <= Duration::from_millis(380), "{hz} Hz: {} frames", at(24));
        }
    }

    #[test]
    fn elastic_overshoots_a_little_then_settles_exactly() {
        let mut w = PhysicsWorld::new(PhysicsMode::Elastic);
        let t0 = Instant::now();
        let to = rect(1000, 0, 800, 600);
        w.animate(1, rect(0, 0, 800, 600), to, None, t0);
        let (shown, _) = run(&mut w, t0, 160.0, Duration::from_secs(3));
        let peak = shown.iter().map(|r| r.x).max().unwrap();
        let overshoot = peak - to.x;
        // zeta 0.66: exp(-pi zeta / sqrt(1 - zeta^2)) = 6.3 % of the travel.
        assert!((45..=85).contains(&overshoot), "overshoot {overshoot} px");
        assert!(!w.is_active());
        let mut settled = Vec::new();
        let mut w2 = PhysicsWorld::new(PhysicsMode::Elastic);
        w2.animate(7, rect(0, 0, 800, 600), to, None, t0);
        let mut now = t0;
        while w2.is_active() {
            now += FRAME;
            w2.step(now, &mut settled);
        }
        assert_eq!(settled, [7]);
        assert_eq!(w2.current(7), None);
    }

    #[test]
    fn retargeting_mid_flight_never_jumps() {
        for mode in [PhysicsMode::Springs, PhysicsMode::Elastic] {
            let mut w = PhysicsWorld::new(mode);
            let t0 = Instant::now();
            w.animate(1, rect(0, 0, 800, 600), rect(1920, 0, 1920, 2000), None, t0);
            let mut settled = Vec::new();
            let mut now = t0;
            for _ in 0..12 {
                now += FRAME;
                w.step(now, &mut settled);
            }
            let before = w.body(1).unwrap().rect;
            let to = rect(0, 0, 1920, 2000);
            assert!(w.animate(1, w.current(1).unwrap(), to, None, now), "a hotkey mid-flight");
            let after = w.body(1).unwrap().rect;
            assert_eq!(before.current(), after.current(), "same place");
            assert_eq!((before.pos.x.v, before.size.x.v), (after.pos.x.v, after.size.x.v), "same speed");
            let mut last = after.current();
            while w.is_active() {
                now += FRAME;
                w.step(now, &mut settled);
                let r = w.current(1).unwrap_or(to);
                assert!((r.x - last.x).abs() < 220, "{last:?} -> {r:?}");
                last = r;
            }
            assert_eq!(last, to);
            // Cancelling (the user grabs it) reports where it is and leaves no timer.
            w.animate(2, rect(0, 0, 100, 100), rect(900, 0, 100, 100), None, now);
            now += FRAME * 4;
            w.step(now, &mut settled);
            let at = w.current(2).unwrap();
            assert_eq!(w.cancel(2), Some(at));
            assert!(!w.is_active() && w.next_frame().is_none());
        }
    }

    #[test]
    fn going_off_ends_every_motion() {
        let mut w = PhysicsWorld::new(PhysicsMode::Springs);
        let now = Instant::now();
        w.animate(3, rect(0, 0, 10, 10), rect(100, 0, 10, 10), None, now);
        w.animate(4, rect(0, 0, 10, 10), rect(0, 100, 10, 10), None, now);
        let mut ended = Vec::new();
        w.set_mode(PhysicsMode::Off, &mut ended);
        ended.sort_unstable();
        assert_eq!(ended, [3, 4]);
        assert!(!w.is_active() && w.next_frame().is_none());
    }

    #[test]
    fn nothing_to_do_starts_no_timer() {
        let mut w = PhysicsWorld::new(PhysicsMode::Springs);
        let r = rect(5, 5, 50, 50);
        assert!(!w.animate(1, r, r, None, Instant::now()));
        assert!(!w.is_active());
    }

    #[test]
    fn drag_velocity_measures_the_last_60_ms_and_is_clamped() {
        let t0 = Instant::now();
        let mut d = DragVelocity::default();
        // Slow start, then 2000 px/s to the right and 500 px/s up for the last 80 ms (1000 Hz mouse).
        for i in 0..200u64 {
            let ms = Duration::from_millis(i);
            let (x, y) = if i < 120 { (i as i32, 500) } else { (120 + 2 * (i as i32 - 120), 500 - (i as i32 - 120) / 2) };
            d.push(x, y, t0 + ms);
        }
        let end = t0 + Duration::from_millis(199);
        let (vx, vy) = d.velocity(end);
        assert!((vx - 2000.0).abs() < 60.0, "vx {vx}");
        assert!((vy + 500.0).abs() < 60.0, "vy {vy}");
        // A pointer that stopped before the release throws nothing.
        assert_eq!(d.velocity(end + Duration::from_millis(100)), (0.0, 0.0));
        // A flick far faster than any hand is cut to MAX_THROW.
        let mut f = DragVelocity::default();
        for i in 0..8u64 {
            f.push(i as i32 * 500, 0, t0 + Duration::from_millis(i));
        }
        let (fx, fy) = f.velocity(t0 + Duration::from_millis(7));
        assert!((fx.hypot(fy) - MAX_THROW).abs() < 1e-6, "{fx} {fy}");
        // An 8000 Hz mouse: the whole 60 ms window counts (480 samples), not just the newest 8 ms.
        let mut fast = DragVelocity::default();
        let mut x = 0.0f64;
        for i in 0..1600u64 {
            // 1000 px/s, then 3000 px/s for the very last 8 ms.
            x += if i >= 1536 { 3000.0 / 8000.0 } else { 1000.0 / 8000.0 };
            fast.push(x.round() as i32, 0, t0 + Duration::from_micros(i * 125));
        }
        let (vx, _) = fast.velocity(t0 + Duration::from_micros(1599 * 125));
        assert!(vx > 1000.0 && vx < 2200.0, "the whole window, not the last 64 samples: {vx}");
        let ptr = fast.samples.as_ptr();
        fast.clear();
        assert_eq!(fast.samples.as_ptr(), ptr, "cleared in place");
        assert_eq!(fast.velocity(t0), (0.0, 0.0));
        // One sample, or none: still.
        let mut one = DragVelocity::default();
        assert_eq!(one.velocity(t0), (0.0, 0.0));
        one.push(5, 5, t0);
        assert_eq!(one.velocity(t0), (0.0, 0.0));
        one.clear();
        assert_eq!(one.velocity(t0), (0.0, 0.0));
    }

    #[test]
    fn a_thrown_window_glides_and_bounces_but_never_leaves_the_workarea() {
        let area = rect(0, 0, 3840, 2088);
        let start = rect(3000, 900, 700, 500);
        for mode in [PhysicsMode::Springs, PhysicsMode::Elastic] {
            for v in [(MAX_THROW, 0.0), (-MAX_THROW, MAX_THROW), (4000.0, -4000.0), (MAX_SPEED, MAX_SPEED)] {
                assert!(is_throw(v));
                let to = glide_target(start, v, area);
                assert!(to.x >= area.x && to.right() <= area.right() && to.y >= area.y && to.bottom() <= area.bottom());
                let mut w = PhysicsWorld::new(mode);
                let t0 = Instant::now();
                w.animate(1, start, to, Some(v), t0);
                w.set_bounds(1, Some(area));
                let (shown, _) = run(&mut w, t0, 160.0, Duration::from_secs(3));
                assert!(!w.is_active());
                for r in shown.iter().chain([&to]) {
                    assert!(
                        r.x >= area.x && r.right() <= area.right() && r.y >= area.y && r.bottom() <= area.bottom(),
                        "{mode:?} {v:?}: {r:?} left the workarea"
                    );
                }
            }
        }
        assert!(!is_throw((100.0, 100.0)));
        // A gentle throw glides a short way with friction.
        let to = glide_target(rect(100, 100, 400, 300), (1000.0, 0.0), area);
        assert_eq!((to.x, to.y), (190, 100));
    }

    #[test]
    fn only_elastic_flicks_springs_drops_a_window_where_it_is_released() {
        let area = rect(0, 0, 3840, 2088);
        let start = rect(1000, 600, 800, 600);
        // Off and springs never carry a released window, however hard it is thrown.
        for v in [(4000.0, -2000.0), (-MAX_THROW, MAX_THROW), (MAX_SPEED, 0.0), (900.0, 300.0), (100.0, 0.0)] {
            assert_eq!(flick(PhysicsMode::Off, start, v, area), None, "{v:?}");
            assert_eq!(flick(PhysicsMode::Springs, start, v, area), None, "{v:?}");
        }
        // Springs never yanks a window slid partly off-screen back inside the workarea either.
        for partly_off in [rect(-400, 600, 800, 600), rect(3400, 1800, 800, 600), rect(1000, -200, 800, 600)] {
            for v in [(4000.0, 0.0), (-4000.0, 0.0), (0.0, 3000.0), (0.0, 0.0)] {
                assert_eq!(flick(PhysicsMode::Springs, partly_off, v, area), None, "{partly_off:?} {v:?}");
            }
        }
        // Elastic keeps its playful carry at full speed...
        assert_eq!(flick(PhysicsMode::Elastic, start, (100.0, 0.0), area), None, "too slow");
        let (el, ev) = flick(PhysicsMode::Elastic, start, (4000.0, -2000.0), area).unwrap();
        assert_eq!((el.x, el.y, ev), (1360, 420, (4000.0, -2000.0)));
        // ...and its workarea edge: a hard throw toward the right edge comes to rest inside it.
        let (edge, _) = flick(PhysicsMode::Elastic, rect(2900, 1400, 900, 600), (MAX_THROW, MAX_THROW), area).unwrap();
        assert!(edge.x >= area.x && edge.right() <= area.right() && edge.y >= area.y && edge.bottom() <= area.bottom());
    }

    #[test]
    fn an_elastic_snap_that_grows_and_moves_never_passes_the_workarea_edge() {
        let area = rect(0, 0, 3840, 2080);
        for (from, to) in [
            (rect(400, 300, 804, 664), rect(1920, 0, 1920, 2080)),
            (rect(2400, 300, 804, 664), rect(0, 0, 1920, 2080)),
            (rect(400, 1300, 804, 664), rect(0, 0, 3840, 2080)),
        ] {
          for (v, hz) in [(None, 160.0), (Some((2500.0, -1500.0)), 160.0), (None, 60.0), (None, 333.0)] {
            let mut w = PhysicsWorld::new(PhysicsMode::Elastic);
            let t0 = Instant::now();
            w.animate(1, from, to, v, t0);
            w.set_bounds(1, Some(area));
            let (shown, _) = run(&mut w, t0, hz, Duration::from_secs(3));
            assert!(!w.is_active());
            for r in &shown {
                assert!(r.x >= 0 && r.y >= 0 && r.right() <= 3840 && r.bottom() <= 2080, "{from:?} -> {to:?} {v:?} {hz}: {r:?}");
            }
          }
        }
    }

    #[test]
    fn a_window_that_starts_outside_the_bounds_is_never_pulled_in_with_a_jump() {
        let mut w = PhysicsWorld::new(PhysicsMode::Springs);
        let t0 = Instant::now();
        let area = rect(0, 0, 1000, 1000);
        w.animate(1, rect(-300, 0, 500, 500), rect(0, 0, 500, 1000), None, t0);
        w.set_bounds(1, Some(area));
        let (shown, _) = run(&mut w, t0, 160.0, Duration::from_secs(2));
        assert!(shown[0].x > -300 && shown[0].x < -250, "first frame {:?}", shown[0]);
    }

    #[test]
    fn the_open_pop_in_scales_and_fades_in_then_stops() {
        let mut w = PhysicsWorld::new(PhysicsMode::Springs);
        let t0 = Instant::now();
        let at = rect(10, 10, 400, 300);
        assert!(w.appear(1, at, t0));
        let first = w.body(1).unwrap().appearance();
        assert_eq!(first, Appearance { scale: Appearance::FROM_SCALE, alpha: 0.0 });
        let mut settled = Vec::new();
        let mut now = t0;
        let mut last = first;
        let mut frames = 0;
        while w.is_active() {
            now += FRAME;
            frames += 1;
            w.step(now, &mut settled);
            let a = w.body(1).map_or(Appearance::SHOWN, Body::appearance);
            assert!(a.alpha >= last.alpha && a.scale >= last.scale, "monotonic");
            assert_eq!(w.current(1).unwrap_or(at), at, "the frame itself stays put");
            last = a;
        }
        assert!(last.is_shown() && settled == [1]);
        assert!(FRAME * frames <= Duration::from_millis(330), "{frames} frames");
        assert!(Appearance::at(-1.0) == Appearance { scale: 0.94, alpha: 0.0 } && Appearance::at(2.0).is_shown());
    }

    #[test]
    fn a_window_that_only_fades_in_is_placed_not_glided() {
        let mut w = PhysicsWorld::new(PhysicsMode::Elastic);
        let t0 = Instant::now();
        let at = rect(100, 100, 400, 300);
        w.appear(1, at, t0);
        assert!(w.only_appearing(1));
        let moved = rect(700, 100, 400, 300);
        w.place(1, moved);
        assert_eq!(w.current(1), Some(moved));
        assert!(w.only_appearing(1));
        // A snap during the pop-in glides as usual.
        w.animate(1, moved, rect(0, 0, 1920, 1000), None, t0);
        assert!(!w.only_appearing(1));
    }

    #[test]
    fn the_frame_pace_follows_the_refresh_rate() {
        let mut w = PhysicsWorld::new(PhysicsMode::Springs);
        assert_eq!(w.frame(), FRAME);
        w.set_refresh_hz(144.0);
        assert_eq!(w.frame(), Duration::from_nanos(6_944_444));
        w.set_frame_period(Duration::from_nanos(6_944_444));
        assert_eq!(w.frame(), Duration::from_nanos(6_944_444), "the exact period, no Hz round trip");
        w.set_refresh_hz(1024.0);
        assert_eq!(w.frame(), Duration::from_nanos(976_563));
        w.set_refresh_hz(8_000.0);
        assert_eq!(w.frame(), MOVE_PACE_MIN, "8000 Hz is the fastest pace");
        w.set_refresh_hz(10_000.0);
        assert_eq!(w.frame(), MOVE_PACE_MIN, "faster outputs still step at 125 us");
        w.set_refresh_hz(100_000.0);
        assert_eq!(w.frame(), MOVE_PACE_MIN);
        w.set_refresh_hz(200_000.0);
        assert_eq!(w.frame(), FRAME, "corrupt (beyond the sanity bound): the default");
        w.set_refresh_hz(24.0);
        assert_eq!(w.frame(), SLOWEST_FRAME, "a 24 Hz TV still steps at 60 Hz");
        w.set_frame_period(Duration::ZERO);
        assert_eq!(w.frame(), FRAME);
        w.set_refresh_hz(f64::NAN);
        assert_eq!(w.frame(), FRAME);
        let t0 = Instant::now();
        w.animate(1, rect(0, 0, 10, 10), rect(500, 0, 10, 10), None, t0);
        assert_eq!(w.next_frame(), Some(t0 + FRAME));
        assert_eq!(w.min_frame(), Some(FRAME));
        assert_eq!(w.next_frame().map(|t| t.saturating_duration_since(t0)), Some(Duration::from_micros(6_250)));
    }

    #[test]
    fn each_body_glides_at_the_pace_of_its_own_output() {
        let mut w = PhysicsWorld::new(PhysicsMode::Springs);
        let t0 = Instant::now();
        let (hz60, hz1024) = (Duration::from_nanos(16_666_667), Duration::from_nanos(976_563));
        w.set_frame_period(hz1024);
        w.animate(1, rect(0, 0, 400, 300), rect(1500, 0, 400, 300), None, t0);
        w.animate(2, rect(4000, 0, 400, 300), rect(5000, 0, 400, 300), None, t0);
        w.set_body_period(2, hz60);
        w.set_body_period(1, hz1024);
        assert_eq!(w.min_frame(), Some(hz1024));
        assert_eq!(w.next_frame(), Some(t0 + hz1024));
        let mut settled = Vec::new();
        let (mut fast, mut slow) = (0, 0);
        let mut now = t0;
        while now < t0 + Duration::from_millis(100) {
            now = w.next_frame().unwrap();
            w.step(now, &mut settled);
            fast += usize::from(w.stepped().contains(&1));
            slow += usize::from(w.stepped().contains(&2));
        }
        assert!((100..=104).contains(&fast), "1024 Hz body: {fast} frames in 100 ms");
        assert!((5..=7).contains(&slow), "60 Hz body: {slow} frames in 100 ms");
        // The two still land exactly on their targets.
        while w.is_active() {
            now = w.next_frame().unwrap();
            w.step(now, &mut settled);
        }
        settled.sort_unstable();
        assert_eq!(settled, [1, 2]);
        // A third body on the same output joins the existing cadence instead of adding wake-ups.
        w.animate(3, rect(0, 0, 10, 10), rect(900, 0, 10, 10), None, now);
        w.animate(4, rect(0, 0, 10, 10), rect(900, 0, 10, 10), None, now + Duration::from_micros(300));
        w.set_body_period(3, hz60);
        w.set_body_period(4, hz60);
        let grids: Vec<Instant> = w.bodies.iter().map(|b| b.grid).collect();
        assert_eq!(grids[0], grids[1], "one shared grid per pace");
    }

    #[test]
    fn stepping_allocates_nothing_once_warm() {
        let mut w = PhysicsWorld::new(PhysicsMode::Elastic);
        let t0 = Instant::now();
        for id in 0..32 {
            w.animate(id, rect(0, 0, 10, 10), rect(1000 + id as i32, 0, 10, 10), None, t0);
        }
        let cap = w.bodies.capacity();
        let mut settled = Vec::with_capacity(64);
        let mut now = t0;
        while w.is_active() {
            now += FRAME;
            w.step(now, &mut settled);
        }
        assert_eq!(w.bodies.capacity(), cap);
        assert_eq!(settled.len(), 32);
        assert!(settled.capacity() == 64);
    }

    #[test]
    fn bounce_with_target_outside_bounds_never_spins_and_max_duration_settles() {
        let mut w = PhysicsWorld::new(PhysicsMode::Elastic);
        let t0 = Instant::now();
        // Window lives inside `bounds`, while its target sits outside (e.g. stale bounds on restore
        // or monitor switch): it must converge monotonically to `to` rather than bouncing forever.
        let bounds = rect(0, 0, 1920, 1080);
        let from = rect(1100, 100, 800, 600);
        let to = rect(2200, 100, 800, 600);
        w.animate(1, from, to, Some((1500.0, 0.0)), t0);
        w.set_bounds(1, Some(bounds));
        let (shown, end) = run(&mut w, t0, 160.0, Duration::from_secs(3));
        assert!(!w.is_active(), "target outside bounds must settle cleanly, got {:?}", shown.last());
        assert!(end - t0 < Duration::from_secs(2));
        // Clear bounds works cleanly too.
        w.animate(2, from, to, None, t0);
        w.set_bounds(2, Some(bounds));
        w.clear_bounds();
        assert_eq!(w.body(2).unwrap().bounds, None);

        // Even if a body somehow never met `at_rest` (e.g. oscillating near boundary), MAX_GLIDE_DURATION
        // settles it unconditionally.
        let mut s_world = PhysicsWorld::new(PhysicsMode::Springs);
        let s0 = Instant::now();
        s_world.animate(9, rect(0, 0, 100, 100), rect(2000, 0, 100, 100), None, s0);
        let mut settled = Vec::new();
        // Force a tiny non-rest perturbation and step at the max-duration boundary.
        s_world.body_mut(9).unwrap().rect.pos.x.x = 1000.0;
        s_world.step(s0 + MAX_GLIDE_DURATION, &mut settled);
        assert_eq!(settled, [9]);
        assert!(!s_world.is_active());
    }

    #[test]
    fn nan_velocity_sanitized_to_zero_and_cadence_locks_to_160_hz() {
        let mut s = Spring1D { x: 10.0, v: f64::NAN, target: 100.0 };
        s.step(SpringParams::ELASTIC, 0.00625);
        assert!(s.x.is_finite() && s.v.is_finite());

        let mut w = PhysicsWorld::new(PhysicsMode::Elastic);
        let t0 = Instant::now();
        assert!(w.animate(1, rect(0, 0, 400, 300), rect(500, 0, 400, 300), Some((f64::NAN, f64::INFINITY)), t0));
        let b = w.body(1).unwrap();
        assert_eq!((b.rect.pos.x.v, b.rect.pos.y.v), (0.0, 0.0));
        // Retarget branch with NaN/inf velocity is also sanitized.
        assert!(w.animate(1, rect(0, 0, 400, 300), rect(700, 0, 400, 300), Some((f64::NEG_INFINITY, f64::NAN)), t0));
        let b = w.body(1).unwrap();
        assert_eq!((b.rect.pos.x.v, b.rect.pos.y.v), (0.0, 0.0));
        assert!(!is_throw((f64::NAN, 5000.0)));
        assert_eq!(glide_target(rect(100, 100, 400, 300), (f64::NAN, f64::INFINITY), rect(0, 0, 1920, 1080)), rect(100, 100, 400, 300));

        // 160 Hz cadence lock: slight 150 us timer wakeup jitter does NOT accumulate phase drift.
        let mut locked = PhysicsWorld::new(PhysicsMode::Springs);
        locked.set_refresh_hz(160.0);
        let f = locked.frame();
        assert_eq!(f, Duration::from_micros(6_250));
        locked.animate(1, rect(0, 0, 400, 300), rect(1600, 0, 400, 300), None, t0);
        let mut settled = Vec::new();
        locked.step(t0 + f + Duration::from_micros(150), &mut settled);
        assert_eq!(locked.next_frame(), Some(t0 + f * 2));
        assert_eq!(locked.stepped(), [1]);
        // A wake-up long before the next frame steps nothing (the main loop sleeps on).
        locked.step(t0 + f + Duration::from_micros(300), &mut settled);
        assert!(locked.stepped().is_empty());
        assert_eq!(locked.next_frame(), Some(t0 + f * 2));

        // X11-timestamped burst velocity survives coalescing and 45ms stillness check.
        let mut dv = DragVelocity::default();
        dv.push_x11(100, 100, 5000, t0);
        dv.push_x11(120, 100, 5005, t0);
        dv.push_x11(140, 100, 5010, t0);
        dv.note_release_x11(5012, t0);
        let (vx, vy) = dv.release_velocity(t0);
        assert!((vx - 4000.0).abs() < 50.0 && vy.abs() < 1e-6, "vx={vx} vy={vy}");
        // Still for 60 ms on X11 clock before release -> zero throw.
        dv.note_release_x11(5080, t0);
        assert_eq!(dv.release_velocity(t0), (0.0, 0.0));
    }
}
