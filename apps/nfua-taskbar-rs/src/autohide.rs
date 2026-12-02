//! Real Taskbar Autohide state machine (`autohide.py` parity).
//!
//! When `cfg.autohide == true`:
//! - Idle hidden: the taskbar unmaps / slides off-screen and leaves a tiny 2px edge sensor
//!   window at the docked monitor edge (`sensor_rect`), reserving zero struts (`_NET_WM_STRUT_PARTIAL = 0`).
//! - Reveal triggers:
//!   1. Pointer enters the 2px edge sensor (or bar window) -> `entered()`
//!   2. Open flyout / context menu / Win+X menu / bar drag -> `reveal("flyout")` + `busy = true`
//!   3. Start Menu opens -> `reveal("startmenu")`
//!   4. Window urgency (`_NET_WM_STATE_DEMANDS_ATTENTION`) -> `reveal("urgent")`
//!   5. XDND drag hover over edge -> `reveal("drag")`
//! - Hiding: `HIDE_MS` (500ms) after the pointer leaves (re-checked while busy), smoothly
//!   sliding over `SHOW_MS` (150ms) and unmapping + re-mapping the 2px edge sensor once hidden.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::BarEdge;

pub const SHOW_MS: u64 = 150;
pub const HIDE_MS: u64 = 500;
pub const SENSOR_PX: i32 = 2;

#[derive(Debug, Clone)]
pub struct AutoHideState {
    pub enabled: bool,
    pub shown: bool,
    /// `0.0` = fully visible, `1.0` = completely hidden off-screen.
    pub offset: f32,
    pub inside: bool,
    anim: Option<(Instant, f32, f32)>,
    hide_at: Option<Instant>,
    pub reveals: Vec<String>,
}

impl AutoHideState {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            shown: !enabled,
            offset: if enabled { 1.0 } else { 0.0 },
            inside: false,
            anim: None,
            hide_at: None,
            reveals: Vec::new(),
        }
    }

    pub fn set_enabled(&mut self, on: bool, now: Instant) {
        if self.enabled == on {
            return;
        }
        self.enabled = on;
        self.anim = None;
        self.hide_at = None;
        if on {
            self.shown = false;
            self.offset = 1.0;
            self.inside = false;
        } else {
            self.shown = true;
            self.offset = 0.0;
        }
        let _ = now;
    }

    /// True when the bar is completely hidden off-screen and the 2px edge sensor should be active.
    pub fn is_fully_hidden(&self) -> bool {
        self.enabled && !self.shown && self.offset >= 0.999
    }

    /// True when either sliding animation or pending hide timer is running.
    pub fn needs_timer(&self) -> bool {
        self.enabled && (self.anim.is_some() || self.hide_at.is_some())
    }

    /// Reveal the taskbar for `why` (`"pointer"`, `"startmenu"`, `"urgent"`, `"flyout"`, `"drag"`).
    pub fn reveal(&mut self, why: &str, instant: bool, now: Instant) {
        if !self.enabled {
            return;
        }
        self.hide_at = None;
        if why != "pointer" || self.reveals.last().map(String::as_str) != Some(why) {
            self.reveals.push(why.to_string());
            if self.reveals.len() > 16 {
                let d = self.reveals.len() - 16;
                self.reveals.drain(..d);
            }
        }
        self.go(0.0, instant, now);
        if !self.inside {
            self.schedule_hide(now);
        }
    }

    /// Begin hiding the taskbar smoothly.
    pub fn hide(&mut self, now: Instant) {
        if self.enabled {
            self.hide_at = None;
            self.go(1.0, false, now);
        }
    }

    /// Pointer entered the 2px edge sensor or the taskbar window.
    pub fn entered(&mut self, now: Instant) {
        self.inside = true;
        if self.enabled {
            self.reveal("pointer", false, now);
        }
    }

    /// Pointer left the taskbar window.
    pub fn left(&mut self, now: Instant) {
        self.inside = false;
        if self.enabled && self.shown {
            self.schedule_hide(now);
        }
    }

    fn schedule_hide(&mut self, now: Instant) {
        self.hide_at = Some(now + Duration::from_millis(HIDE_MS));
    }

    fn go(&mut self, target: f32, instant: bool, now: Instant) {
        self.shown = target <= 0.001;
        if instant || (self.offset - target).abs() < 0.001 {
            self.offset = target;
            self.anim = None;
            return;
        }
        self.anim = Some((now, self.offset, target));
    }

    /// Advance animation / hide deadline. Returns `true` if window position or map state changed.
    pub fn tick(&mut self, now: Instant, busy: bool) -> bool {
        if !self.enabled {
            return false;
        }
        let mut changed = false;

        if let Some((start, from, to)) = self.anim {
            let elapsed = now.saturating_duration_since(start).as_secs_f32() * 1000.0;
            let frac = (elapsed / SHOW_MS as f32).clamp(0.0, 1.0);
            let next = from + (to - from) * frac;
            if (next - self.offset).abs() > 0.0005 {
                self.offset = next;
                changed = true;
            }
            if frac >= 1.0 {
                self.offset = to;
                self.anim = None;
                changed = true;
            }
        }

        if let Some(deadline) = self.hide_at {
            if now >= deadline {
                if self.inside || busy {
                    self.hide_at = Some(now + Duration::from_millis(HIDE_MS));
                } else {
                    self.hide_at = None;
                    self.hide(now);
                    changed = true;
                }
            }
        }

        changed
    }

    /// Compute the taskbar's current `[x, y, w, h]` interpolated between shown and off-screen hidden.
    pub fn bar_position(&self, shown_rect: [i32; 4], mon_rect: [i32; 4], edge: BarEdge) -> [i32; 4] {
        let [x, y, w, h] = shown_rect;
        if !self.enabled || self.offset <= 0.001 {
            return shown_rect;
        }
        let [mx, my, mw, mh] = mon_rect;
        let (hx, hy) = match edge {
            BarEdge::Bottom => (x, my + mh - 1),
            BarEdge::Top => (x, my - h + 1),
            BarEdge::Left => (mx - w + 1, y),
            BarEdge::Right => (mx + mw - 1, y),
        };
        let k = self.offset.clamp(0.0, 1.0);
        let nx = (x as f32 + (hx - x) as f32 * k).round() as i32;
        let ny = (y as f32 + (hy - y) as f32 * k).round() as i32;
        [nx, ny, w, h]
    }

    /// Tiny 2px edge sensor rectangle sitting along the docked monitor edge while hidden.
    pub fn sensor_rect(mon_rect: [i32; 4], edge: BarEdge) -> [i32; 4] {
        let [mx, my, mw, mh] = mon_rect;
        match edge {
            BarEdge::Bottom => [mx, my + mh - SENSOR_PX, mw.max(1), SENSOR_PX],
            BarEdge::Top => [mx, my, mw.max(1), SENSOR_PX],
            BarEdge::Left => [mx, my, SENSOR_PX, mh.max(1)],
            BarEdge::Right => [mx + mw - SENSOR_PX, my, SENSOR_PX, mh.max(1)],
        }
    }

    pub fn to_json(&self) -> Value {
        let recent: Vec<&String> = self.reveals.iter().rev().take(8).rev().collect();
        json!({
            "on": self.enabled,
            "shown": self.shown,
            "offset": (self.offset as f64 * 100.0).round() / 100.0,
            "inside": self.inside,
            "reveals": recent,
        })
    }
}
