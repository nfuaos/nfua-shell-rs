//! Alpha -> 1-bit SHAPE for small 32-bit ARGB popups.
//!
//! No compositor owns the screen, so the X server shows a depth-32 window's colour channels and
//! ignores alpha: premultiplied "fully transparent" pixels (`0x00000000`) show as black boxes,
//! soft shadows as dark halos (Wine layered windows of CEF launchers, Electron `transparent`
//! windows, Chromium frameless popups with an ARGB visual). Instead of compositing, the alpha
//! channel becomes the window's bounding and input shape: pixels at alpha >= 50 % stay, the rest
//! become real holes. Edges are hard 1-bit, which matches the sharp-pixel style; no GPU work,
//! no added latency.
//!
//! Only small windows are watched (both sides at most `MAX_LOGICAL_SIDE` logical px and at most
//! `MAX_PIXELS` physical px), never one with a bounding shape of its own; an input shape of the
//! client's own stays untouched. While a fullscreen game is in use nothing is enrolled and nothing
//! is read back. A DAMAGE watch (bounding box) tells what to read again; the alpha of the whole
//! window is kept as a bitmap so only the damaged rectangle is fetched, at most once per
//! `MIN_INTERVAL` and at most `READ_BUDGET` pixels per event drain. Nothing is read before the
//! first damage, and an empty shape is never sent: an all-transparent window stays unshaped.
//! Every shape the WM set is taken off again when the window leaves (unmap, reparent, too big).

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::cookie::VoidCookie;
use x11rb::protocol::damage::{self, ReportLevel};
use x11rb::protocol::shape::{self, ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    ClipOrdering, ConnectionExt as _, GetGeometryReply, ImageFormat, ImageOrder, Rectangle, Window,
};
use x11rb::rust_connection::RustConnection;

use crate::geom::Rect;

/// Largest side (logical px) of a watched window: menus, dropdowns, tooltips, toasts.
pub const MAX_LOGICAL_SIDE: i32 = 1024;
/// Largest watched window in physical pixels: one full readback is at most 1 MiB.
pub const MAX_PIXELS: i64 = 512 * 512;
/// Physical pixels read back per event drain at most; the rest waits for the next drain.
pub const READ_BUDGET: i64 = MAX_PIXELS;
/// More rectangles than this (a dithered or noisy alpha) is not a shape worth sending.
pub const MAX_RECTS: usize = 8192;
/// At most one readback per window this often (a 1000 Hz animation does not cost 1000 reads).
pub const MIN_INTERVAL: Duration = Duration::from_millis(4);
/// Windows mapped during a fullscreen game that wait for it to end, at most.
const MAX_DEFERRED: usize = 64;
/// Own shape requests per kind still waiting for their ShapeNotify, at most.
const MAX_ECHOES: usize = 64;
/// Alpha at or above this is opaque.
const ALPHA_IN: u8 = 128;

/// Shape kinds the WM may set, by index.
const KINDS: [SK; 2] = [SK::BOUNDING, SK::INPUT];
const BOUNDING: usize = 0;
const INPUT: usize = 1;

/// One shape rectangle `(x, y, width, height)` in window coordinates.
pub type MaskRect = (i16, i16, u16, u16);

/// Per-pixel "in the shape" bits of a `w x h` window, row-major, 64 pixels per word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlphaBits {
    w: usize,
    h: usize,
    words: usize,
    bits: Vec<u64>,
}

impl AlphaBits {
    /// All pixels in (unknown parts stay visible until read).
    pub fn opaque(w: usize, h: usize) -> Self {
        let words = w.div_ceil(64).max(1);
        let mut b = Self { w, h, words, bits: vec![!0u64; words * h] };
        b.clear_tail();
        b
    }

    fn clear_tail(&mut self) {
        let rem = self.w % 64;
        if rem == 0 {
            return;
        }
        let mask = (1u64 << rem) - 1;
        for row in 0..self.h {
            self.bits[row * self.words + self.words - 1] &= mask;
        }
    }

    pub fn get(&self, x: usize, y: usize) -> bool {
        x < self.w && y < self.h && self.bits[y * self.words + x / 64] >> (x % 64) & 1 == 1
    }

    fn set(&mut self, x: usize, y: usize, on: bool) {
        let i = y * self.words + x / 64;
        let m = 1u64 << (x % 64);
        if on {
            self.bits[i] |= m;
        } else {
            self.bits[i] &= !m;
        }
    }

    /// Take the alpha of a ZPixmap 32 bpp image of the rectangle at `(x0, y0)` (`stride` bytes per
    /// row, `alpha_at` = byte offset of alpha in a pixel: 3 for LSB-first servers, 0 for MSB).
    pub fn update(&mut self, area: (usize, usize, usize, usize), data: &[u8], stride: usize, alpha_at: usize) {
        let (x0, y0, w, h) = area;
        for row in 0..h {
            let y = y0 + row;
            if y >= self.h {
                break;
            }
            let line = data.get(row * stride..).unwrap_or(&[]);
            for col in 0..w {
                let x = x0 + col;
                if x >= self.w {
                    break;
                }
                let a = line.get(col * 4 + alpha_at).copied().unwrap_or(0xff);
                self.set(x, y, a >= ALPHA_IN);
            }
        }
    }

    pub fn all_in(&self) -> bool {
        let full = AlphaBits::opaque(self.w, self.h);
        self.bits == full.bits
    }

    /// The bits as y-x banded rectangles: runs per row, consecutive identical rows merged.
    /// `None` when there would be more than `MAX_RECTS`.
    pub fn rects(&self) -> Option<Vec<MaskRect>> {
        let mut out: Vec<MaskRect> = Vec::new();
        let mut band: Vec<(usize, usize)> = Vec::new();
        let mut band_y = 0usize;
        let mut band_h = 0usize;
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let flush = |out: &mut Vec<MaskRect>, band: &[(usize, usize)], y: usize, h: usize| {
            for &(x, w) in band {
                out.push((x as i16, y as i16, w as u16, h as u16));
            }
        };
        for y in 0..self.h {
            runs.clear();
            let mut x = 0;
            while x < self.w {
                if !self.get(x, y) {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < self.w && self.get(x, y) {
                    x += 1;
                }
                runs.push((start, x - start));
            }
            if band_h > 0 && runs == band {
                band_h += 1;
                continue;
            }
            flush(&mut out, &band, band_y, band_h);
            if out.len() > MAX_RECTS {
                return None;
            }
            band.clone_from(&runs);
            band_y = y;
            band_h = 1;
        }
        flush(&mut out, &band, band_y, band_h);
        (out.len() <= MAX_RECTS).then_some(out)
    }

    /// The shape to send: `None` when the window should carry none (fully opaque, too complex, or
    /// nothing at all opaque yet: an empty shape would hide the window and stop its damage).
    pub fn mask(&self) -> Option<Vec<MaskRect>> {
        if self.all_in() {
            return None;
        }
        self.rects().filter(|r| !r.is_empty())
    }
}

/// Size limits of a watched window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest side in physical px.
    pub max_side: i32,
    /// The whole screen: windows covering it are never shaped.
    pub screen: Rect,
}

/// Whether a `w x h` window (physical px) is small enough to be watched.
pub fn fits(w: i32, h: i32, l: Limits) -> bool {
    w > 0
        && h > 0
        && w <= l.max_side
        && h <= l.max_side
        && i64::from(w) * i64::from(h) <= MAX_PIXELS
        && !(w >= l.screen.w && h >= l.screen.h)
}

/// Whether a window of `depth` and size `w x h` is one to shape from its alpha.
pub fn wanted(depth: u8, w: i32, h: i32, l: Limits, own_bounding: bool) -> bool {
    depth == 32 && !own_bounding && fits(w, h, l)
}

/// Whether input rectangles of a window of `geo` are the default (no input shape of its own).
fn whole_input(rects: &[Rectangle], geo: &GetGeometryReply) -> bool {
    let bw = i32::from(geo.border_width);
    matches!(rects, [r] if i32::from(r.x) <= -bw && i32::from(r.y) <= -bw
        && i32::from(r.x) + i32::from(r.width) >= i32::from(geo.width) + bw
        && i32::from(r.y) + i32::from(r.height) >= i32::from(geo.height) + bw)
}

/// `a` was sent before `b` (16-bit sequence numbers, wrapping).
fn before(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) < 0
}

#[derive(Debug)]
struct Watch {
    damage: u32,
    bits: AlphaBits,
    /// Damaged area still to read (window coordinates); `None` until the first damage.
    dirty: Option<Rect>,
    last_read: Option<Instant>,
    /// Kinds the WM shapes: the bounding shape, and the input shape unless the client set its own.
    shapes: [bool; 2],
    /// Kinds that carry a shape set by the WM right now.
    owned: [bool; 2],
    /// The mask set last (`None`: no shape from the WM).
    sent: Option<Vec<MaskRect>>,
    /// Sequence numbers of own shape requests per kind whose ShapeNotify is still to come.
    echo: [VecDeque<u16>; 2],
    /// ShapeNotify from before these sequence numbers was already seen by the enrollment.
    since: [u16; 2],
}

impl Watch {
    fn new(damage: u32, w: usize, h: usize, shapes: [bool; 2], since: [u16; 2]) -> Self {
        Self {
            damage,
            bits: AlphaBits::opaque(w, h),
            dirty: None,
            last_read: None,
            shapes,
            owned: [false; 2],
            sent: None,
            echo: [VecDeque::new(), VecDeque::new()],
            since,
        }
    }
}

/// A request the shaper has to send.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    /// Set (`Some`) or clear (`None`) one shape kind; `watched`: its ShapeNotify is expected back.
    Shape { win: Window, kind: usize, rects: Option<Vec<MaskRect>>, watched: bool },
    DestroyDamage(u32),
}

/// Every watched depth-32 popup.
#[derive(Debug, Default)]
pub struct AlphaShaper {
    watches: HashMap<Window, Watch>,
    /// Mapped while a fullscreen game ran: enrolled once it ends (if still mapped).
    deferred: Vec<Window>,
    deferred_since: Option<Instant>,
    /// Unmapped or reparented away: let go at the end of the drain unless destroyed meanwhile.
    leaving: Vec<Window>,
    /// The last flush left damage over for lack of budget.
    carry_at: Option<Instant>,
    ops: Vec<Op>,
}

fn union(a: Option<Rect>, b: Rect) -> Rect {
    match a {
        None => b,
        Some(a) => {
            let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
            let (x1, y1) = (a.right().max(b.right()), a.bottom().max(b.bottom()));
            Rect::new(x0, y0, x1 - x0, y1 - y0)
        }
    }
}

impl AlphaShaper {
    pub fn watches(&self, win: Window) -> bool {
        self.watches.contains_key(&win)
    }

    /// Watched windows.
    pub fn len(&self) -> usize {
        self.watches.len()
    }

    pub fn is_empty(&self) -> bool {
        self.watches.is_empty()
    }

    /// Watched windows that carry a shape set by the WM.
    pub fn shaped(&self) -> usize {
        self.watches.values().filter(|w| w.owned.iter().any(|&o| o)).count()
    }

    /// Windows waiting for the fullscreen game to end.
    pub fn deferred(&self) -> usize {
        self.deferred.len()
    }

    /// Start watching `win` when it is a small depth-32 window without a bounding shape of its own.
    /// While `paused` (a fullscreen game is in use) it only waits, without asking the server.
    pub fn consider(&mut self, conn: &RustConnection, win: Window, limits: Limits, paused: bool) {
        if self.note_mapped(win, paused) {
            self.send(conn);
            self.enroll(conn, &[win], limits);
        }
    }

    /// `win` was mapped: `true` when it should be enrolled now.
    fn note_mapped(&mut self, win: Window, paused: bool) -> bool {
        // Unmapped and mapped again within one drain: start over with a clean window.
        if self.leaving.contains(&win) {
            self.retire(win);
        }
        if self.watches.contains_key(&win) {
            return false;
        }
        if paused {
            if !self.deferred.contains(&win) && self.deferred.len() < MAX_DEFERRED {
                self.deferred.push(win);
                self.deferred_since.get_or_insert_with(Instant::now);
            }
            return false;
        }
        self.deferred.retain(|&w| w != win);
        true
    }

    /// Ask about every window in `wins` at once and watch the ones that qualify.
    fn enroll(&mut self, conn: &RustConnection, wins: &[Window], limits: Limits) {
        // Shape events first: a change the client makes from here on is seen.
        let asked: Vec<_> = wins
            .iter()
            .map(|&win| {
                let _ = shape::select_input(conn, win, true).map(VoidCookie::ignore_error);
                let geo = conn.get_geometry(win).ok();
                let ext = conn.shape_query_extents(win).ok();
                let input = conn.shape_get_rectangles(win, SK::INPUT).ok();
                (win, geo, ext, input)
            })
            .collect();
        for (win, geo, ext, input) in asked {
            let since_bounding = ext.as_ref().map(|c| c.sequence_number() as u16);
            let since_input = input.as_ref().map(|c| c.sequence_number() as u16);
            let g = geo.and_then(|c| c.reply().ok());
            let e = ext.and_then(|c| c.reply().ok());
            let i = input.and_then(|c| c.reply().ok());
            let (Some(g), Some(e), Some(i), Some(sb), Some(si)) = (g, e, i, since_bounding, since_input) else {
                continue;
            };
            if !wanted(g.depth, g.width.into(), g.height.into(), limits, e.bounding_shaped) {
                continue;
            }
            let Ok(id) = conn.generate_id() else { continue };
            let Ok(made) = damage::create(conn, id, win, ReportLevel::BOUNDING_BOX) else { continue };
            made.ignore_error();
            let mut shapes = [true; 2];
            shapes[INPUT] = whole_input(&i.rectangles, &g);
            let (w, h) = (usize::from(g.width), usize::from(g.height));
            self.watches.insert(win, Watch::new(id, w, h, shapes, [sb, si]));
        }
    }

    /// A damage report; `true` when it belonged to a watched window.
    pub fn damaged(&mut self, damage_id: u32, win: Window, area: Rectangle) -> bool {
        match self.watches.get_mut(&win).filter(|w| w.damage == damage_id) {
            Some(w) => {
                let r = Rect::new(area.x.into(), area.y.into(), area.width.into(), area.height.into());
                w.dirty = Some(union(w.dirty, r));
                true
            }
            None => false,
        }
    }

    /// The window changed size (a real ConfigureNotify).
    pub fn resized(&mut self, conn: &RustConnection, win: Window, w: u16, h: u16, limits: Limits) {
        self.note_resized(win, w, h, limits);
        self.send(conn);
    }

    /// Too big now: let it go. Otherwise the old mask no longer matches the content: it is taken
    /// off (the new parts must show and report damage) and everything is unknown again.
    fn note_resized(&mut self, win: Window, w: u16, h: u16, limits: Limits) {
        if self.leaving.contains(&win) {
            return;
        }
        let Some(wt) = self.watches.get(&win) else { return };
        if (wt.bits.w, wt.bits.h) == (usize::from(w), usize::from(h)) {
            return;
        }
        // Checked before anything of the new size is allocated.
        if !fits(w.into(), h.into(), limits) {
            self.retire(win);
            return;
        }
        let Some(wt) = self.watches.get_mut(&win) else { return };
        for (kind, owned) in wt.owned.iter_mut().enumerate() {
            if std::mem::take(owned) {
                self.ops.push(Op::Shape { win, kind, rects: None, watched: true });
            }
        }
        wt.sent = None;
        wt.bits = AlphaBits::opaque(w.into(), h.into());
        // Damage not read yet stays due; the rest comes with the repaint.
        wt.dirty = wt.dirty.and_then(|d| d.intersect(Rect::new(0, 0, w.into(), h.into())));
    }

    /// Unmapped or reparented away (window still there): its shape is taken off at the end of the
    /// drain, unless it is destroyed first.
    pub fn left(&mut self, win: Window) {
        self.deferred.retain(|&w| w != win);
        if self.watches.contains_key(&win) && !self.leaving.contains(&win) {
            self.leaving.push(win);
        }
    }

    /// Destroyed: the server freed its damage object with it, nothing is sent.
    pub fn destroyed(&mut self, win: Window) {
        self.watches.remove(&win);
        self.deferred.retain(|&w| w != win);
        self.leaving.retain(|&w| w != win);
    }

    /// Stop watching a window that still exists: take the WM's shapes off it, free its damage.
    fn retire(&mut self, win: Window) {
        self.leaving.retain(|&w| w != win);
        self.deferred.retain(|&w| w != win);
        let Some(w) = self.watches.remove(&win) else { return };
        for (kind, _) in w.owned.iter().enumerate().filter(|(_, &owned)| owned) {
            self.ops.push(Op::Shape { win, kind, rects: None, watched: false });
        }
        self.ops.push(Op::DestroyDamage(w.damage));
    }

    /// A ShapeNotify of `win` (`seq`: its sequence number). One not caused by the WM means the
    /// client shapes that kind itself: the WM keeps off it (and off the window for a bounding one).
    pub fn shape_changed(&mut self, win: Window, kind: SK, seq: u16) {
        let Some(kind) = KINDS.iter().position(|&k| k == kind) else { return };
        let Some(w) = self.watches.get_mut(&win) else { return };
        if before(seq, w.since[kind]) {
            return;
        }
        let echo = &mut w.echo[kind];
        // An echo older than this event never comes (the request failed).
        while echo.front().is_some_and(|&s| before(s, seq)) {
            echo.pop_front();
        }
        if echo.front() == Some(&seq) {
            echo.pop_front();
            return;
        }
        w.shapes[kind] = false;
        w.owned[kind] = false;
        if kind == BOUNDING {
            self.retire(win);
        }
    }

    /// When a deferred readback or enrollment is due.
    pub fn due(&self, paused: bool) -> Option<Instant> {
        if paused {
            return None;
        }
        let deferred = self.deferred_since.filter(|_| !self.deferred.is_empty());
        self.watches
            .values()
            .filter(|w| w.dirty.is_some())
            .filter_map(|w| w.last_read.map(|t| t + MIN_INTERVAL))
            .chain(self.carry_at)
            .chain(deferred)
            .min()
    }

    /// End of every event drain: let go of windows that left, then (not while `paused`, a
    /// fullscreen game in use) enroll deferred windows and read back the damaged alpha of the due
    /// windows within the budget. Only the part of a window on the screen can be read.
    pub fn flush(&mut self, conn: &RustConnection, root: Window, now: Instant, paused: bool, limits: Limits) {
        for win in std::mem::take(&mut self.leaving) {
            self.retire(win);
        }
        if !paused {
            let wins = std::mem::take(&mut self.deferred);
            self.deferred_since = None;
            if !wins.is_empty() {
                self.send(conn);
                self.enroll(conn, &wins, limits);
            }
            self.read_back(conn, root, now, limits.screen);
        }
        self.send(conn);
    }

    /// Due windows, oldest read first, whose damage fits into `READ_BUDGET` together.
    fn pick(&mut self, now: Instant) -> Vec<(Window, Rect)> {
        let mut due: Vec<(Option<Instant>, Window)> = self
            .watches
            .iter()
            .filter(|(_, w)| w.dirty.is_some() && w.last_read.is_none_or(|t| now >= t + MIN_INTERVAL))
            .map(|(&win, w)| (w.last_read, win))
            .collect();
        due.sort_unstable();
        self.carry_at = None;
        let mut budget = READ_BUDGET;
        let mut picked = Vec::new();
        for (_, win) in due {
            let Some(w) = self.watches.get_mut(&win) else { continue };
            let full = Rect::new(0, 0, w.bits.w as i32, w.bits.h as i32);
            let Some(area) = w.dirty.and_then(|d| d.intersect(full)) else {
                w.dirty = None;
                continue;
            };
            let px = i64::from(area.w) * i64::from(area.h);
            if px > budget {
                self.carry_at = Some(now);
                continue;
            }
            budget -= px;
            w.last_read = Some(now);
            w.dirty = None;
            picked.push((win, area));
        }
        picked
    }

    fn read_back(&mut self, conn: &RustConnection, root: Window, now: Instant, screen: Rect) {
        let picked = self.pick(now);
        if picked.is_empty() {
            return;
        }
        let alpha_at = if conn.setup().image_byte_order == ImageOrder::MSB_FIRST { 0 } else { 3 };
        // Every question of a round is sent before the first answer is awaited.
        let placed: Vec<_> = picked
            .into_iter()
            .map(|(win, area)| {
                if let Some(w) = self.watches.get(&win) {
                    let _ = damage::subtract(conn, w.damage, x11rb::NONE, x11rb::NONE).map(VoidCookie::ignore_error);
                }
                (win, area, conn.translate_coordinates(win, root, 0, 0).ok())
            })
            .collect();
        let images: Vec<_> = placed
            .into_iter()
            .filter_map(|(win, area, at)| {
                let at = at?.reply().ok()?;
                let on_screen =
                    Rect::new(screen.x - i32::from(at.dst_x), screen.y - i32::from(at.dst_y), screen.w, screen.h);
                let r = area.intersect(on_screen)?;
                let img = conn.get_image(ImageFormat::Z_PIXMAP, win, r.x as i16, r.y as i16, r.w as u16, r.h as u16, !0);
                Some((win, r, img.ok()?))
            })
            .collect();
        for (win, r, img) in images {
            let Some(img) = img.reply().ok().filter(|i| i.depth == 32) else { continue };
            let Some(w) = self.watches.get_mut(&win) else { continue };
            let stride = img.data.len() / (r.h as usize).max(1);
            w.bits.update((r.x as usize, r.y as usize, r.w as usize, r.h as usize), &img.data, stride, alpha_at);
            self.apply(win);
        }
    }

    /// Queue the shape requests that bring `win` to the mask of its bits.
    fn apply(&mut self, win: Window) {
        let Some(w) = self.watches.get_mut(&win) else { return };
        let want = w.bits.mask();
        if want == w.sent {
            return;
        }
        for kind in 0..KINDS.len() {
            if !w.shapes[kind] {
                continue;
            }
            match &want {
                Some(rects) => {
                    self.ops.push(Op::Shape { win, kind, rects: Some(rects.clone()), watched: true });
                    w.owned[kind] = true;
                }
                None if w.owned[kind] => {
                    self.ops.push(Op::Shape { win, kind, rects: None, watched: true });
                    w.owned[kind] = false;
                }
                None => {}
            }
        }
        w.sent = want;
    }

    /// Send the queued requests. Errors (the window died meanwhile) are dropped quietly.
    fn send(&mut self, conn: &RustConnection) {
        for op in std::mem::take(&mut self.ops) {
            match op {
                Op::Shape { win, kind, rects, watched } => {
                    let sent = match &rects {
                        Some(rects) => {
                            let rects: Vec<Rectangle> =
                                rects.iter().map(|&(x, y, width, height)| Rectangle { x, y, width, height }).collect();
                            shape::rectangles(conn, SO::SET, KINDS[kind], ClipOrdering::YX_BANDED, win, 0, 0, &rects)
                        }
                        None => shape::mask(conn, SO::SET, KINDS[kind], win, 0, 0, x11rb::NONE),
                    };
                    let Ok(cookie) = sent else { continue };
                    let seq = cookie.sequence_number() as u16;
                    cookie.ignore_error();
                    if let Some(w) = self.watches.get_mut(&win).filter(|_| watched) {
                        let echo = &mut w.echo[kind];
                        if echo.len() >= MAX_ECHOES {
                            echo.pop_front();
                        }
                        echo.push_back(seq);
                    }
                }
                Op::DestroyDamage(id) => {
                    let _ = damage::destroy(conn, id).map(VoidCookie::ignore_error);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `w x h` premultiplied BGRA image from an alpha function (LSB-first byte order).
    fn image(w: usize, h: usize, alpha: impl Fn(usize, usize) -> u8) -> Vec<u8> {
        let mut v = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let a = alpha(x, y);
                v.extend_from_slice(&[a / 2, a / 2, a / 2, a]);
            }
        }
        v
    }

    fn rect(x: i16, y: i16, w: u16, h: u16) -> MaskRect {
        (x, y, w, h)
    }

    fn area(x: i16, y: i16, width: u16, height: u16) -> Rectangle {
        Rectangle { x, y, width, height }
    }

    const SCREEN: Rect = Rect { x: 0, y: 0, w: 3840, h: 2160 };
    const LIMITS: Limits = Limits { max_side: 2048, screen: SCREEN };

    /// A shaper watching `win` (`w x h`) with damage object `damage`.
    fn watching(win: Window, damage: u32, w: usize, h: usize) -> AlphaShaper {
        let mut s = AlphaShaper::default();
        s.watches.insert(win, Watch::new(damage, w, h, [true; 2], [0; 2]));
        s
    }

    /// Read a full `w x h` image of `win` through the same path as a real readback.
    fn read(s: &mut AlphaShaper, win: Window, img: &[u8]) {
        let w = s.watches.get_mut(&win).unwrap();
        let (bw, bh) = (w.bits.w, w.bits.h);
        w.bits.update((0, 0, bw, bh), img, bw * 4, 3);
        s.apply(win);
    }

    fn shape_ops(s: &AlphaShaper) -> Vec<(usize, Option<usize>)> {
        s.ops
            .iter()
            .filter_map(|op| match op {
                Op::Shape { kind, rects, .. } => Some((*kind, rects.as_ref().map(Vec::len))),
                Op::DestroyDamage(_) => None,
            })
            .collect()
    }

    #[test]
    fn a_shadow_margin_becomes_a_hole() {
        // 20x12 popup: 2 px soft shadow (alpha 60) around an opaque body.
        let (w, h) = (20, 12);
        let img = image(w, h, |x, y| if (2..18).contains(&x) && (2..10).contains(&y) { 255 } else { 60 });
        let mut b = AlphaBits::opaque(w, h);
        b.update((0, 0, w, h), &img, w * 4, 3);
        assert!(!b.all_in());
        assert_eq!(b.rects().unwrap(), vec![rect(2, 2, 16, 8)], "one band of identical rows");
    }

    #[test]
    fn transparent_corners_give_banded_rectangles() {
        // 8x6 with the four corner pixels transparent (premultiplied zero).
        let (w, h) = (8, 6);
        let img = image(w, h, |x, y| if (x == 0 || x == 7) && (y == 0 || y == 5) { 0 } else { 255 });
        let mut b = AlphaBits::opaque(w, h);
        b.update((0, 0, w, h), &img, w * 4, 3);
        assert_eq!(
            b.rects().unwrap(),
            vec![rect(1, 0, 6, 1), rect(0, 1, 8, 4), rect(1, 5, 6, 1)]
        );
    }

    #[test]
    fn the_threshold_is_half_alpha_and_msb_servers_read_byte_zero() {
        let (w, h) = (4, 1);
        let lsb = image(w, h, |x, _| [127, 128, 255, 0][x]);
        let mut b = AlphaBits::opaque(w, h);
        b.update((0, 0, w, h), &lsb, w * 4, 3);
        assert_eq!((0..4).map(|x| b.get(x, 0)).collect::<Vec<_>>(), [false, true, true, false]);
        let msb: Vec<u8> = lsb.chunks(4).flat_map(|p| [p[3], p[2], p[1], p[0]]).collect();
        let mut m = AlphaBits::opaque(w, h);
        m.update((0, 0, w, h), &msb, w * 4, 0);
        assert_eq!(m, b);
    }

    #[test]
    fn a_damaged_rectangle_updates_only_its_pixels() {
        let (w, h) = (70, 3);
        let mut b = AlphaBits::opaque(w, h);
        assert!(b.all_in());
        // Clear pixels 64..70 of row 1 (crosses the first 64-bit word) with a padded stride.
        let img = image(6, 1, |_, _| 0);
        let mut padded = img.clone();
        padded.extend_from_slice(&[0xaa; 8]);
        b.update((64, 1, 6, 1), &padded, 32, 3);
        assert!(!b.get(64, 1) && !b.get(69, 1) && b.get(63, 1) && b.get(64, 0));
        assert_eq!(b.rects().unwrap(), vec![rect(0, 0, 70, 1), rect(0, 1, 64, 1), rect(0, 2, 70, 1)]);
        // Back to opaque: no shape needed any more.
        b.update((64, 1, 6, 1), &image(6, 1, |_, _| 255), 24, 3);
        assert!(b.all_in());
        // Out-of-range updates are clipped, never panic.
        b.update((68, 2, 10, 5), &image(10, 5, |_, _| 0), 40, 3);
        assert!(!b.get(69, 2) && b.get(67, 2));
    }

    #[test]
    fn noise_is_too_complex_and_nothing_opaque_is_no_shape_at_all() {
        let (w, h) = (256, 256);
        let img = image(w, h, |x, y| if (x + y) % 2 == 0 { 255 } else { 0 });
        let mut b = AlphaBits::opaque(w, h);
        b.update((0, 0, w, h), &img, w * 4, 3);
        assert!(b.rects().is_none(), "a checkerboard is 32768 rectangles");
        assert_eq!(b.mask(), None);
        let empty = AlphaBits { bits: vec![0; 4], ..AlphaBits::opaque(10, 4) };
        assert_eq!(empty.rects().unwrap(), Vec::<MaskRect>::new());
        assert_eq!(empty.mask(), None, "an empty shape is never sent");
        assert_eq!(AlphaBits::opaque(10, 4).mask(), None, "fully opaque needs none");
    }

    #[test]
    fn only_small_depth32_windows_without_their_own_bounding_shape() {
        assert!(wanted(32, 600, 400, LIMITS, false));
        assert!(!wanted(24, 600, 400, LIMITS, false), "ordinary windows");
        assert!(!wanted(32, 600, 400, LIMITS, true), "the client shaped it itself");
        assert!(!wanted(32, 2049, 100, LIMITS, false), "too long a side");
        assert!(!wanted(32, 3840, 2160, Limits { max_side: 4096, screen: SCREEN }, false), "fullscreen-sized");
        assert!(!wanted(32, 0, 10, LIMITS, false));
    }

    #[test]
    fn the_physical_pixel_cap_holds_at_every_size() {
        assert_eq!(MAX_PIXELS, 262_144);
        assert!(fits(512, 512, LIMITS));
        assert!(fits(2048, 128, LIMITS), "a long thin toast");
        assert!(!fits(513, 512, LIMITS));
        assert!(!fits(1200, 800, LIMITS), "a large menu at 200 %: 1 MiB+ per read");
        assert!(!fits(65535, 65535, LIMITS));
        assert!(!fits(65535, 5, Limits { max_side: i32::MAX, screen: SCREEN }), "the cap alone stops it");
        assert!(!fits(i32::MAX, i32::MAX, Limits { max_side: i32::MAX, screen: Rect::new(0, 0, i32::MAX, 1) }));
    }

    #[test]
    fn a_resize_to_65535_retires_the_watch_without_allocating() {
        let mut s = watching(7, 70, 100, 50);
        read(&mut s, 7, &image(100, 50, |x, _| if x < 90 { 255 } else { 0 }));
        assert_eq!(shape_ops(&s), [(BOUNDING, Some(1)), (INPUT, Some(1))]);
        s.ops.clear();
        s.note_resized(7, 65535, 65535, LIMITS);
        assert!(!s.watches(7), "retired");
        // The WM's shapes come off, the damage object is freed once.
        assert_eq!(
            s.ops,
            [
                Op::Shape { win: 7, kind: BOUNDING, rects: None, watched: false },
                Op::Shape { win: 7, kind: INPUT, rects: None, watched: false },
                Op::DestroyDamage(70),
            ]
        );
        s.ops.clear();
        s.note_resized(7, 65535, 65535, LIMITS);
        assert!(s.ops.is_empty(), "nothing more for a window no longer watched");
    }

    #[test]
    fn a_resize_takes_the_old_mask_off_and_keeps_unread_damage() {
        let mut s = watching(7, 70, 100, 50);
        read(&mut s, 7, &image(100, 50, |x, _| if x < 90 { 255 } else { 0 }));
        s.ops.clear();
        assert!(s.damaged(70, 7, area(80, 10, 30, 30)));
        s.note_resized(7, 120, 40, LIMITS);
        assert_eq!(shape_ops(&s), [(BOUNDING, None), (INPUT, None)], "cleared at once");
        let w = &s.watches[&7];
        assert_eq!((w.bits.w, w.bits.h, w.sent.clone(), w.owned), (120, 40, None, [false; 2]));
        assert_eq!(w.dirty, Some(Rect::new(80, 10, 30, 30)));
        // Fully opaque new content: nothing to send, nothing left on the window.
        s.ops.clear();
        read(&mut s, 7, &image(120, 40, |_, _| 255));
        assert!(s.ops.is_empty());
    }

    #[test]
    fn a_fade_in_never_gets_an_empty_shape() {
        let mut s = watching(7, 70, 40, 20);
        let body = |a: u8| move |x: usize, y: usize| if (4..36).contains(&x) && (4..16).contains(&y) { a } else { 0 };
        // Not painted yet (zeros) and the first fade frames below half alpha: no shape at all.
        for a in [0, 40, 100, 127] {
            read(&mut s, 7, &image(40, 20, body(a)));
            assert!(s.ops.is_empty(), "alpha {a}");
            assert_eq!(s.watches[&7].sent, None);
        }
        read(&mut s, 7, &image(40, 20, body(200)));
        assert_eq!(s.watches[&7].sent, Some(vec![rect(4, 4, 32, 12)]));
        assert_eq!(shape_ops(&s), [(BOUNDING, Some(1)), (INPUT, Some(1))]);
        // Fading out to nothing takes the shape off instead of sending an empty one.
        s.ops.clear();
        read(&mut s, 7, &image(40, 20, body(10)));
        assert_eq!(shape_ops(&s), [(BOUNDING, None), (INPUT, None)]);
        assert_eq!(s.shaped(), 0);
    }

    #[test]
    fn a_client_input_shape_is_left_alone() {
        let mut s = AlphaShaper::default();
        s.watches.insert(7, Watch::new(70, 40, 20, [true, false], [0; 2]));
        read(&mut s, 7, &image(40, 20, |x, _| if x < 30 { 255 } else { 0 }));
        assert_eq!(shape_ops(&s), [(BOUNDING, Some(1))], "only the bounding shape");
        s.ops.clear();
        s.left(7);
        s.retire(7);
        assert_eq!(shape_ops(&s), [(BOUNDING, None)], "only the WM's own shape comes off");
    }

    #[test]
    fn nothing_is_read_before_the_first_damage() {
        let mut s = watching(7, 70, 40, 20);
        let t = Instant::now();
        assert!(s.pick(t).is_empty());
        assert_eq!(s.due(false), None);
        assert!(s.damaged(70, 7, area(0, 0, 40, 20)));
        assert_eq!(s.pick(t), [(7, Rect::new(0, 0, 40, 20))]);
    }

    #[test]
    fn damage_accumulates_and_readbacks_are_paced() {
        let mut s = watching(7, 70, 100, 50);
        assert!(!s.damaged(71, 7, area(0, 0, 1, 1)), "another damage object");
        assert!(!s.damaged(70, 8, area(0, 0, 1, 1)), "another window");
        assert!(s.damaged(70, 7, area(10, 5, 4, 4)));
        assert!(s.damaged(70, 7, area(2, 20, 3, 3)));
        assert_eq!(s.watches[&7].dirty, Some(Rect::new(2, 5, 12, 18)));
        let t = Instant::now();
        assert_eq!(s.due(false), None, "never read yet: flushed at the end of the drain");
        s.watches.get_mut(&7).unwrap().last_read = Some(t);
        assert_eq!(s.due(false), Some(t + MIN_INTERVAL));
        assert_eq!(s.due(true), None, "nothing while a fullscreen game runs");
        assert!(s.pick(t).is_empty(), "too soon after the last read");
        assert_eq!(s.pick(t + MIN_INTERVAL), [(7, Rect::new(2, 5, 12, 18))]);
    }

    #[test]
    fn the_readback_budget_carries_the_rest_to_the_next_drain() {
        let mut s = AlphaShaper::default();
        for win in 1..=3u32 {
            s.watches.insert(win, Watch::new(win + 100, 512, 512, [true; 2], [0; 2]));
            assert!(s.damaged(win + 100, win, area(0, 0, 512, 512)));
        }
        let t = Instant::now();
        assert_eq!(s.pick(t).len(), 1, "one full window per drain");
        assert_eq!(s.due(false), Some(t), "the rest is due right away");
        let next = t + Duration::from_micros(10);
        let second = s.pick(next);
        assert_eq!(second.len(), 1);
        assert!(s.watches.values().filter(|w| w.dirty.is_some()).count() == 1);
        // Read windows wait their interval, the unread one goes first.
        let third = s.pick(next);
        assert_eq!(third.len(), 1);
        assert!(s.pick(next).is_empty() && s.due(false).is_none(), "all read");
    }

    #[test]
    fn enrollment_waits_for_the_end_of_a_fullscreen_game() {
        let mut s = AlphaShaper::default();
        assert!(!s.note_mapped(7, true), "no questions to the server while a game runs");
        assert!(!s.note_mapped(7, true));
        assert_eq!(s.deferred(), 1);
        assert_eq!(s.due(true), None);
        assert!(s.due(false).is_some(), "due as soon as the game ends");
        // Unmapped before the game ended: forgotten.
        s.left(7);
        assert_eq!(s.deferred(), 0);
        for win in 0..(MAX_DEFERRED as u32 + 10) {
            s.note_mapped(win, true);
        }
        assert_eq!(s.deferred(), MAX_DEFERRED, "bounded");
        assert!(s.note_mapped(500, false));
    }

    #[test]
    fn a_reused_popup_loses_its_mask_and_is_watched_again() {
        let mut s = watching(7, 70, 40, 20);
        read(&mut s, 7, &image(40, 20, |x, _| if x < 30 { 255 } else { 0 }));
        s.ops.clear();
        // Unmapped and mapped again in one drain.
        s.left(7);
        assert!(s.note_mapped(7, false), "enrolled anew");
        assert!(!s.watches(7));
        assert_eq!(shape_ops(&s), [(BOUNDING, None), (INPUT, None)]);
        assert_eq!(s.ops.last(), Some(&Op::DestroyDamage(70)));
        // Unmapped and destroyed in one drain: the server freed everything, nothing is sent.
        let mut s = watching(8, 80, 40, 20);
        read(&mut s, 8, &image(40, 20, |x, _| if x < 30 { 255 } else { 0 }));
        s.ops.clear();
        s.left(8);
        s.destroyed(8);
        assert!(s.leaving.is_empty() && s.ops.is_empty() && !s.watches(8));
    }

    #[test]
    fn own_shape_echoes_are_told_from_client_changes() {
        let mut s = watching(7, 70, 40, 20);
        s.watches.get_mut(&7).unwrap().echo = [VecDeque::from([10, 12]), VecDeque::from([11])];
        s.watches.get_mut(&7).unwrap().owned = [true; 2];
        s.shape_changed(7, SK::BOUNDING, 10);
        s.shape_changed(7, SK::INPUT, 11);
        assert!(s.watches(7) && s.watches[&7].shapes == [true; 2], "our own changes");
        // The client sets its own input shape (after our 11 was seen, before 12 was processed).
        s.shape_changed(7, SK::INPUT, 11);
        assert_eq!((s.watches[&7].shapes, s.watches[&7].owned), ([true, false], [true, false]));
        // Echo 12 never came (failed); a later client bounding shape retires the watch.
        s.shape_changed(7, SK::BOUNDING, 14);
        assert!(!s.watches(7));
        assert_eq!(s.ops, [Op::DestroyDamage(70)], "neither shape is the WM's any more");
        // Before the enrollment questions: already seen, ignored.
        let mut s = AlphaShaper::default();
        s.watches.insert(9, Watch::new(90, 40, 20, [true; 2], [65530, 65531]));
        s.shape_changed(9, SK::BOUNDING, 65529);
        assert!(s.watches(9));
        s.shape_changed(9, SK::BOUNDING, 3);
        assert!(!s.watches(9), "sequence numbers wrap");
    }
}
