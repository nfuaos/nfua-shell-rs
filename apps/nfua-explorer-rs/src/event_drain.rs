//! Per-tick X11 event drain policy for the File Explorer main loop.
//!
//! The main window is created with `BackPixmap::NONE`, so on an uncomposited X server any
//! area uncovered by a moving override-redirect window (the file drag ghost, popups) keeps
//! the stale pixels of that window until Explorer blits its backbuffer again. Two rules keep
//! that blit immediate:
//!
//! 1. `Expose` / `NoExposure` / `GraphicsExposure` never flush the coalesced `MotionNotify`.
//!    Flushing motion runs `handle_motion`, which during a file drag moves the ghost (queueing
//!    a fresh `Expose`) and performs X11 round-trips (buffering yet more events). Doing that on
//!    every `Expose` kept the drain loop alive for the whole drag without ever presenting.
//! 2. An `Expose` on the main window is answered straight from the already rendered
//!    backbuffer (`present_rect`) unless a full re-render is pending anyway.
//!
//! A per-tick event budget bounds the drain so redraw/present always gets a turn even under
//! a sustained high-rate pointer stream.

use x11rb::protocol::xproto::Window;
use x11rb::protocol::Event;

/// Maximum number of X11 events handled before the loop yields to motion handling and redraw.
pub const DRAIN_BUDGET: usize = 256;

/// Coalesces `MotionNotify` across a single drain pass and counts the pass's event budget.
#[derive(Debug)]
pub struct MotionCoalescer<M> {
    pending: Option<M>,
    handled: usize,
    budget: usize,
}

impl<M> MotionCoalescer<M> {
    pub fn new(budget: usize) -> Self {
        Self { pending: None, handled: 0, budget: budget.max(1) }
    }

    /// `true` once this pass has handled its whole budget; the caller should stop draining.
    pub fn budget_exhausted(&self) -> bool {
        self.handled >= self.budget
    }

    /// Account for one event about to be handled.
    pub fn count(&mut self) {
        self.handled += 1;
    }

    /// Replace the pending motion with a newer sample.
    pub fn push_motion(&mut self, m: M) {
        self.pending = Some(m);
    }

    /// Called for every non-motion event: returns the pending motion when `ev` is order
    /// sensitive (buttons, keys, focus, client messages...) and must observe the latest
    /// pointer position first. Exposure events keep the motion coalesced.
    pub fn before_event(&mut self, ev: &Event) -> Option<M> {
        if flushes_pending_motion(ev) {
            self.pending.take()
        } else {
            None
        }
    }

    /// The motion still pending at the end of the pass (handled exactly once per pass).
    pub fn take_final(&mut self) -> Option<M> {
        self.pending.take()
    }
}

/// Whether `ev` must see the coalesced pointer motion applied before it is handled.
pub fn flushes_pending_motion(ev: &Event) -> bool {
    !matches!(
        ev,
        Event::Expose(_) | Event::NoExposure(_) | Event::GraphicsExposure(_) | Event::MotionNotify(_)
    )
}

/// What to do with an `Expose` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExposeAction {
    /// Blit this rectangle of the main window's backbuffer right now.
    PresentRect { x: i32, y: i32, w: i32, h: i32 },
    /// Repaint the drag ghost from its own backbuffer.
    RepaintGhost,
    /// Schedule a full render (backbuffer not ready or a render is already pending).
    Redraw,
    /// Nothing to do (hidden window).
    Ignore,
}

/// Decide how to answer an `Expose` on `window`.
///
/// `frame_ready` means the backbuffer holds a complete, current frame for the window size
/// (the window has been mapped and presented at least once).
pub fn expose_action(
    window: Window,
    rect: (i32, i32, i32, i32),
    main_win: Window,
    ghost_win: Option<Window>,
    visible: bool,
    need_redraw: bool,
    frame_ready: bool,
) -> ExposeAction {
    if ghost_win == Some(window) {
        return ExposeAction::RepaintGhost;
    }
    if !visible {
        return ExposeAction::Ignore;
    }
    if window == main_win && frame_ready && !need_redraw {
        let (x, y, w, h) = rect;
        return ExposeAction::PresentRect { x, y, w, h };
    }
    ExposeAction::Redraw
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::{ButtonPressEvent, ExposeEvent, MotionNotifyEvent};

    const MAIN: Window = 0x0040_0001;
    const GHOST: Window = 0x0040_0099;

    fn motion(x: i16) -> Event {
        Event::MotionNotify(MotionNotifyEvent { event: MAIN, event_x: x, event_y: 10, root_x: x, root_y: 10, ..Default::default() })
    }

    fn expose(window: Window, x: u16, count: u16) -> Event {
        Event::Expose(ExposeEvent { window, x, y: 5, width: 120, height: 36, count, ..Default::default() })
    }

    /// What one simulated drain pass did, mirroring the real main loop step for step.
    #[derive(Default, Debug)]
    struct Pass {
        /// `handle_motion` calls (each one moves the drag ghost while a file drag is active).
        ghost_moves: Vec<i16>,
        /// `present_rect` blits answered straight from the backbuffer.
        presents: Vec<(i32, i32, i32, i32)>,
        ghost_repaints: usize,
        redraw: bool,
        consumed: usize,
    }

    fn run_pass(queue: &mut std::collections::VecDeque<Event>, need_redraw: bool, budget: usize) -> Pass {
        let mut out = Pass { redraw: need_redraw, ..Default::default() };
        let mut mc: MotionCoalescer<i16> = MotionCoalescer::new(budget);
        while !mc.budget_exhausted() {
            let Some(ev) = queue.pop_front() else { break };
            mc.count();
            out.consumed += 1;
            match ev {
                Event::MotionNotify(m) => mc.push_motion(m.event_x),
                other => {
                    if let Some(x) = mc.before_event(&other) {
                        out.ghost_moves.push(x);
                    }
                    if let Event::Expose(e) = other {
                        let rect = (i32::from(e.x), i32::from(e.y), i32::from(e.width), i32::from(e.height));
                        match expose_action(e.window, rect, MAIN, Some(GHOST), true, out.redraw, true) {
                            ExposeAction::PresentRect { x, y, w, h } => out.presents.push((x, y, w, h)),
                            ExposeAction::RepaintGhost => out.ghost_repaints += 1,
                            ExposeAction::Redraw => out.redraw = true,
                            ExposeAction::Ignore => {}
                        }
                    }
                }
            }
        }
        if let Some(x) = mc.take_final() {
            out.ghost_moves.push(x);
        }
        out
    }

    #[test]
    fn interleaved_motion_and_expose_move_ghost_once_and_present_every_expose() {
        // A drag across the window: every ghost move uncovers a strip of the main window.
        let mut q: std::collections::VecDeque<Event> = (0..40)
            .flat_map(|i| [motion(i * 10), expose(MAIN, (i * 10) as u16, 0)])
            .collect();
        let pass = run_pass(&mut q, false, DRAIN_BUDGET);
        assert!(q.is_empty());
        // The ghost is moved exactly once, to the newest pointer sample — not once per Expose.
        assert_eq!(pass.ghost_moves, vec![390]);
        // Every uncovered strip is blitted from the backbuffer immediately, no re-render.
        assert_eq!(pass.presents.len(), 40);
        assert_eq!(pass.presents[0], (0, 5, 120, 36));
        assert!(!pass.redraw);
    }

    #[test]
    fn order_sensitive_events_still_see_latest_motion_first() {
        let mut q: std::collections::VecDeque<Event> = [
            motion(5),
            expose(MAIN, 0, 0),
            motion(7),
            Event::ButtonPress(ButtonPressEvent { event: MAIN, ..Default::default() }),
            motion(9),
        ]
        .into_iter()
        .collect();
        let pass = run_pass(&mut q, false, DRAIN_BUDGET);
        // Flushed once before the button (latest sample 7), once at the end (9).
        assert_eq!(pass.ghost_moves, vec![7, 9]);
        assert_eq!(pass.presents.len(), 1);
    }

    #[test]
    fn expose_during_pending_render_defers_to_full_redraw() {
        let mut q: std::collections::VecDeque<Event> = [expose(MAIN, 0, 0)].into_iter().collect();
        let pass = run_pass(&mut q, true, DRAIN_BUDGET);
        assert!(pass.presents.is_empty());
        assert!(pass.redraw);
    }

    #[test]
    fn ghost_expose_repaints_ghost_not_main_window() {
        let mut q: std::collections::VecDeque<Event> = [expose(GHOST, 0, 0)].into_iter().collect();
        let pass = run_pass(&mut q, false, DRAIN_BUDGET);
        assert_eq!(pass.ghost_repaints, 1);
        assert!(pass.presents.is_empty());
        assert!(!pass.redraw);
    }

    #[test]
    fn endless_event_stream_is_bounded_per_pass() {
        // A 1000 Hz+ pointer stream that never lets the queue run dry.
        let mut q: std::collections::VecDeque<Event> = (0..10_000)
            .flat_map(|i| [motion((i % 2000) as i16), expose(MAIN, 0, 0)])
            .collect();
        let pass = run_pass(&mut q, false, DRAIN_BUDGET);
        assert_eq!(pass.consumed, DRAIN_BUDGET);
        assert_eq!(pass.ghost_moves.len(), 1);
        assert!(!q.is_empty(), "the rest waits for the next pass, after redraw/present");
    }

    #[test]
    fn expose_before_first_frame_or_hidden() {
        assert_eq!(
            expose_action(MAIN, (0, 0, 10, 10), MAIN, None, true, false, false),
            ExposeAction::Redraw
        );
        assert_eq!(
            expose_action(MAIN, (0, 0, 10, 10), MAIN, None, false, false, true),
            ExposeAction::Ignore
        );
    }

    #[test]
    fn only_exposure_events_keep_motion_coalesced() {
        assert!(!flushes_pending_motion(&expose(MAIN, 0, 0)));
        assert!(!flushes_pending_motion(&motion(1)));
        assert!(flushes_pending_motion(&Event::ButtonPress(ButtonPressEvent::default())));
    }
}
