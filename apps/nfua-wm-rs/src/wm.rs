//! Window manager state: adopting, framing, placing, stacking, focusing and releasing clients.

use crate::client::{Client, Life, State, WinType};
use crate::composite::{self, Engine, Facts, Mode};
use crate::framesync::{self, FrameSync};
use crate::config::{FocusMode, WmConfig};
use crate::ewmh::{Ewmh, ALL_DESKTOPS};
use crate::frame::{self, Button, Buttons, Metrics, Renderer, TitleLook};
use crate::geom::{
    self, centred, clamp_into, client_origin_without_frame, frame_origin, Extents, Rect, ResizeEdges, Strut,
};
use crate::hung::HungDialogs;
use crate::keys::{Action, Keys};
use crate::memory::{self, Memory};
use crate::menu::{self, Choice};
use crate::snap::{self, Dir, Magnet, Preview, Step, Target, Zone};
use crate::stack;
use crate::xi2::{self, Watcher};
use nfua_common_rs::shm_surface::detect_scale_strict;
use nfua_common_rs::theme;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ButtonIndex, ChangeWindowAttributesAux, ClientMessageEvent, ClipOrdering,
    ConfigureNotifyEvent, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode,
    GrabStatus, Gravity, InputFocus, MapState, ModMask, PropMode, Rectangle, SetMode, StackMode, Window,
    WindowClass, CONFIGURE_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::CURRENT_TIME;

const WM_STATE_WITHDRAWN: u32 = 0;
const WM_STATE_NORMAL: u32 = 1;
pub const WM_STATE_ICONIC: u32 = 3;

/// A client that leaves a ping unanswered this long counts as hung.
const PING_TIMEOUT: Duration = Duration::from_secs(5);

/// Buttons that focus and raise on click; the wheel scrolls without focusing.
const FOCUS_BUTTONS: [ButtonIndex; 3] = [ButtonIndex::M1, ButtonIndex::M2, ButtonIndex::M3];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragOp {
    Move,
    Resize(ResizeEdges),
}

/// Interactive move or resize in progress (pointer actively grabbed).
#[derive(Debug, Clone, Copy)]
pub struct Drag {
    pub win: Window,
    pub op: DragOp,
    start: (i32, i32),
    origin: Rect,
    /// The pointer left the click threshold.
    began: bool,
    /// Snap zone under the pointer, applied on release.
    target: Option<Target>,
    /// Glue at the left and right screen edge (moves only).
    magnet: Magnet,
}

/// Why a client leaves our management.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leave {
    /// The WM is exiting: hand it back to the root, mapped, states intact.
    Release,
    /// The client withdrew its window.
    Withdrawn,
    /// The window is destroyed or was taken by another parent.
    Gone,
}

/// Optional new position / size of a geometry request, in client terms.
#[derive(Debug, Clone, Copy, Default)]
pub struct GeomRequest {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub w: Option<i32>,
    pub h: Option<i32>,
    pub gravity: Option<Gravity>,
    /// Apply the client's size hints (pager and user requests, not the client's own).
    pub constrain: bool,
}

pub struct Wm {
    pub x: Ewmh,
    pub conf: WmConfig,
    pub renderer: Renderer,
    pub cursors: CursorManager,
    pub screen: Rect,
    pub monitors: Vec<Rect>,
    pub clients: HashMap<Window, Client>,
    pub frames: HashMap<Window, Window>,
    /// Mapping order (`_NET_CLIENT_LIST`).
    list: Vec<Window>,
    /// Raise order, oldest first; input of [`stack::order`].
    raised: Vec<Window>,
    /// Bottom-to-top order the server currently has.
    stacked: Vec<Window>,
    pub focus: Option<Window>,
    /// Most recently focused last.
    mru: Vec<Window>,
    pub desktops: u32,
    pub desktop: u32,
    pub showing_desktop: bool,
    pub hover: Option<(Window, Button)>,
    pub pressed: Option<(Window, Button)>,
    pub drag: Option<Drag>,
    /// Events read while waiting for a server timestamp.
    pub queue: VecDeque<Event>,
    struts: Vec<Strut>,
    engine: Engine,
    /// Frame counters of all windows that have one.
    pub sync: FrameSync,
    /// Clients whose need for off-screen drawing has to be looked at again.
    pub recheck: HashSet<Window>,
    /// Resize ring windows and their clients.
    pub grips: HashMap<Window, Window>,
    pub memory: Memory,
    pub keys: Keys,
    pub raw: Option<Watcher>,
    pub menu: Option<menu::Open>,
    preview: Preview,
    /// Open menus and switchers of the shell that manage themselves, and where they opened.
    shell_popups: HashMap<Window, Rect>,
    /// Dock that holds the keyboard right now.
    pub focused_dock: Option<Window>,
    /// Deadline until which the root cursor shows animated `AppStarting` (arrow + spinner).
    pub app_starting_until: Option<Instant>,
    /// Detached `--hung-dialog` helpers currently open per client window.
    hung_dialogs: HungDialogs,
    /// Last published value of root `_NFUA_FULLSCREEN_ACTIVE`.
    fullscreen_active: Option<bool>,
}

impl Wm {
    pub fn new(x: Ewmh, conf: WmConfig) -> Self {
        let scale = detect_scale_strict(Some(&x.conn), x.screen).max(1.0);
        let depth = x.conn.setup().roots[x.screen].root_depth;
        let renderer = Renderer::new(&x.conn, depth, Metrics::new(scale, conf.titlebar_height));
        let cursors = CursorManager::new(&x.conn, x.screen, scale);
        let screen = x.screen_rect();
        let monitors = x.monitors(screen);
        let engine = Engine::probe(&x, conf.composite_backend);
        let sync = FrameSync::probe(&x);
        let desktop = x
            .get32(x.root, x.atoms._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL, 1)
            .first()
            .map_or(0, |&d| d.min(conf.workspaces - 1));
        Self {
            desktops: conf.workspaces,
            x, conf, renderer, cursors, screen, monitors, desktop,
            clients: HashMap::new(), frames: HashMap::new(),
            list: Vec::new(), raised: Vec::new(), stacked: Vec::new(), mru: Vec::new(),
            focus: None, showing_desktop: false, hover: None, pressed: None, drag: None,
            queue: VecDeque::new(), struts: Vec::new(),
            engine, sync, recheck: HashSet::new(), grips: HashMap::new(),
            memory: Memory::load(memory::path()),
            keys: Keys::default(), raw: None, menu: None, preview: Preview::default(),
            shell_popups: HashMap::new(), focused_dock: None,
            app_starting_until: None,
            hung_dialogs: HungDialogs::default(),
            fullscreen_active: None,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Start and end
    // -----------------------------------------------------------------------------------------

    /// Publish root properties and adopt every window that is already there.
    pub fn start(&mut self) {
        self.x.publish_identity();
        self.x.publish_desktops(self.desktops, self.desktop);
        self.x.watch_monitors();
        self.cursors.set_root_arrow(&self.x.conn);
        self.publish_workarea();
        // The previous WM left this; our own focus choice replaces it below.
        let old_active = self
            .x
            .get32(self.x.root, self.x.atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, 1)
            .first()
            .copied();
        let focused = self.x.conn.get_input_focus().ok().and_then(|c| c.reply().ok()).map(|r| r.focus);

        let tree = self.x.conn.query_tree(self.x.root).ok().and_then(|c| c.reply().ok());
        let children = tree.map(|t| t.children).unwrap_or_default();
        let (wanted, other): (Vec<Window>, Vec<Window>) = children.into_iter().partition(|&w| self.adoptable(w));
        for w in other {
            self.watch_unmanaged(w);
            self.popup_mapped(w);
        }
        self.x.place_ceiling(wanted.last().copied());
        for w in wanted {
            self.manage(w, true);
        }
        self.sync_visibility();
        self.update_fullscreen_active();
        self.restack();
        let pick = [focused, old_active].into_iter().flatten().find(|w| {
            self.clients.get(w).is_some_and(|c| c.shown && c.focusable())
        });
        match pick {
            Some(w) => self.set_focus(Some(w)),
            None => self.focus_next(None),
        }
        self.apply_inputs(true, true);
    }

    /// Bring key grabs and the raw input watcher in line with the settings.
    fn apply_inputs(&mut self, keys: bool, raw: bool) {
        let (conn, root) = (&self.x.conn, self.x.root);
        if keys && self.conf.key_bindings {
            self.keys.grab(conn, root);
        } else if keys {
            self.keys.release(conn, root);
        }
        if raw {
            if let Some(w) = self.raw.take() {
                w.stop(conn, root);
            }
            if xi2::needed(self.conf.raw_input_hooks) {
                self.raw = Watcher::start(conn, root);
            }
        }
    }

    /// The keyboard layout changed: the same keys may have other codes now.
    pub fn keymap_changed(&mut self) {
        if let Some(w) = self.raw.as_mut() {
            w.keymap_changed(&self.x.conn);
        }
        if self.conf.key_bindings {
            self.keys.grab(&self.x.conn, self.x.root);
        }
    }

    fn adoptable(&self, w: Window) -> bool {
        let c = &self.x.conn;
        let attrs = c.get_window_attributes(w).ok().and_then(|c| c.reply().ok());
        attrs.is_some_and(|a| {
            !a.override_redirect
                && a.class != WindowClass::INPUT_ONLY
                && (a.map_state != MapState::UNMAPPED || self.x.read_wm_state(w) == Some(WM_STATE_ICONIC))
        })
    }

    /// Give every client back to the root, mapped and in its stacking slot, and drop the claim to be
    /// the window manager. The check window (selection owner) goes last: it is the signal for the next
    /// WM that everything is released.
    pub fn shutdown(&mut self) {
        self.end_drag();
        self.hung_dialogs.shutdown();
        let active = self.focus.take();
        for w in self.stacked.clone() {
            self.unmanage(w, Leave::Release);
        }
        for w in self.list.clone() {
            self.unmanage(w, Leave::Release);
        }
        self.memory.flush();
        self.keys.release(&self.x.conn, self.x.root);
        if let Some(w) = self.raw.take() {
            w.stop(&self.x.conn, self.x.root);
        }
        self.renderer.idle(&self.x.conn);
        self.cursors.release(&self.x.conn);
        self.x.retract_identity();
        self.fullscreen_active = Some(false);
        self.x.set_cardinals(self.x.root, self.x.atoms._NFUA_FULLSCREEN_ACTIVE, &[0]);
        let c = &self.x.conn;
        let _ = c.set_input_focus(InputFocus::POINTER_ROOT, active.unwrap_or(InputFocus::POINTER_ROOT.into()), CURRENT_TIME);
        let _ = c.change_window_attributes(
            self.x.root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
        );
        let _ = c.destroy_window(self.x.check);
        self.sync.release_all(&self.x);
        let _ = c.sync();
    }

    // -----------------------------------------------------------------------------------------
    // Manage / unmanage
    // -----------------------------------------------------------------------------------------

    /// Take over `win`. `adopt` is set for windows found at startup.
    pub fn manage(&mut self, win: Window, adopt: bool) {
        if self.clients.contains_key(&win) {
            return;
        }
        let c = &self.x.conn;
        // Select first, then read: no property change can slip between the two.
        let _ = c.change_window_attributes(
            win,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE | EventMask::FOCUS_CHANGE),
        );
        let (Some(attrs), Some(geo)) = (
            c.get_window_attributes(win).ok().and_then(|c| c.reply().ok()),
            c.get_geometry(win).ok().and_then(|c| c.reply().ok()),
        ) else {
            return; // already gone
        };
        if attrs.override_redirect || attrs.class == WindowClass::INPUT_ONLY {
            let _ = c.map_window(win);
            return;
        }

        let x = &self.x;
        let transient_for = x.read_transient(win);
        let kind = x.read_kind(win, transient_for.is_some());
        let (input, urgent, iconic) = x.read_wm_hints(win);
        let (instance, class) = x.read_class(win);
        let mut state = State::from_atoms(
            &x.atoms,
            &x.get32(win, x.atoms._NET_WM_STATE, AtomEnum::ATOM, 64),
        );
        state.hidden = if adopt { x.read_wm_state(win) == Some(WM_STATE_ICONIC) } else { iconic };
        state.hidden &= !kind.is_shell();
        state.attention |= urgent;
        let parent_desktop = transient_for.and_then(|p| self.clients.get(&p)).map(|p| p.desktop);
        let desktop = if kind.is_shell() {
            None
        } else {
            x.read_desktop(win)
                .or(parent_desktop)
                .unwrap_or(Some(self.desktop))
                .map(|d| d.min(self.desktops - 1))
        };
        let mut client = Client {
            win, frame: x11rb::NONE, title: x11rb::NONE, grip: x11rb::NONE, grip_at: None,
            kind, state,
            motif: x.read_motif(win),
            hints: x.read_size_hints(win),
            protocols: x.read_protocols(win),
            input,
            name: x.read_title(win),
            listed: self.conf.wants_composite(&instance, &class),
            counters: x.read_counters(win),
            bypass: x.read_bypass(win),
            redirect: None,
            icon: None,
            life: Life::Fine,
            snap: None,
            instance, class, transient_for, desktop,
            strut: x.read_strut(win, self.screen),
            float: Rect::new(geo.x.into(), geo.y.into(), geo.width.into(), geo.height.into()),
            outer: Rect::default(),
            extents: Extents::NONE,
            orig_border: geo.border_width,
            shown: false,
            client_mapped: attrs.map_state != MapState::UNMAPPED,
            ignore_unmaps: 0,
            grabbed: false, shaped: false, painted: None,
        };
        if !client.can_maximize() {
            client.state.max_h = false;
            client.state.max_v = false;
        }
        if kind.framed() {
            client.icon = x.read_icon(win, self.renderer.metrics.icon as u32).map(Arc::new);
        }
        match self.adopted_snap(&client).filter(|_| adopt) {
            Some((float, zone)) => (client.float, client.snap) = (float, Some(zone)),
            None => client.float = self.initial_geometry(&client, adopt),
        }
        if self.frame_client(&mut client).is_err() {
            // Died meanwhile, or the server refused the reparent: leave the window unmanaged but usable.
            let _ = self.x.conn.destroy_window(client.frame);
            let _ = self.x.conn.destroy_window(client.grip);
            let _ = self.x.conn.map_window(win);
            return;
        }

        self.frames.insert(client.frame, win);
        self.grips.insert(client.grip, win);
        self.list.push(win);
        self.raised.push(win);
        self.clients.insert(win, client);
        self.watch_children(win);
        self.watch_frames(win);
        self.read_shape(win);
        self.apply_geometry(win, true);
        self.write_state(win);
        self.write_desktop(win);
        self.write_allowed_actions(win);
        self.update_client_list();
        self.update_struts();
        self.update_grab(win);
        if adopt {
            return; // start() finishes the whole batch at once
        }
        if !self.clients[&win].kind.is_shell() {
            self.clear_app_starting();
        }

        let c = &self.clients[&win];
        let wants_focus = c.kind.takes_focus_on_map()
            && c.focusable()
            && !c.state.hidden
            && c.on_desktop(self.desktop)
            && self.x.read_user_time(win) != Some(0);
        if wants_focus {
            self.showing_desktop(false);
        } else if c.kind.takes_focus_on_map() {
            self.lower_below_focus(win);
        }
        self.restack();
        self.sync_visibility();
        self.update_fullscreen_active();
        if wants_focus {
            self.set_focus(Some(win));
        }
    }

    /// A window that must not steal the focus must not cover the focused one either.
    fn lower_below_focus(&mut self, win: Window) {
        if let Some(at) = self.focus.and_then(|f| self.raised.iter().position(|&w| w == f)) {
            self.raised.retain(|&w| w != win);
            self.raised.insert(at, win);
        }
    }

    /// Create the frame and move the client into it.
    fn frame_client(&self, c: &mut Client) -> Result<(), Box<dyn std::error::Error>> {
        let conn = &self.x.conn;
        c.frame = conn.generate_id()?;
        c.title = conn.generate_id()?;
        c.grip = conn.generate_id()?;
        let pointer = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        conn.create_window(
            0, c.grip, self.x.root, -10, -10, 1, 1, 0, WindowClass::INPUT_ONLY, x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().override_redirect(1).event_mask(pointer),
        )?;
        let mask = EventMask::SUBSTRUCTURE_REDIRECT
            | EventMask::SUBSTRUCTURE_NOTIFY
            | pointer
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, c.frame, self.x.root, -10, -10, 1, 1, 0,
            WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().override_redirect(1).event_mask(mask),
        )?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, c.title, c.frame, 0, 0, 1, 1, 0,
            WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )?;
        // If the WM ever dies, the server itself hands every client in the save-set back to the root.
        conn.change_save_set(SetMode::INSERT, c.win)?;
        conn.configure_window(c.win, &ConfigureWindowAux::new().border_width(0))?;
        conn.reparent_window(c.win, c.frame, 0, 0)?.check()?;
        Ok(())
    }

    pub fn unmanage(&mut self, win: Window, how: Leave) {
        self.remember(win);
        self.drop_redirect(win);
        self.hung_dialogs.dismiss(win);
        let Some(c) = self.clients.remove(&win) else { return };
        if self.drag.is_some_and(|d| d.win == win) {
            self.end_drag();
        }
        self.frames.remove(&c.frame);
        self.grips.remove(&c.grip);
        self.recheck.remove(&win);
        for l in [&mut self.list, &mut self.raised, &mut self.stacked, &mut self.mru] {
            l.retain(|&w| w != win);
        }
        self.hover = self.hover.filter(|h| h.0 != win);
        self.pressed = self.pressed.filter(|h| h.0 != win);

        let conn = &self.x.conn;
        let a = &self.x.atoms;
        if how != Leave::Gone {
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            );
            let _ = shape::select_input(conn, win, false);
            let _ = conn.ungrab_button(ButtonIndex::ANY, win, ModMask::ANY);
            let (x, y) = client_origin_without_frame(c.outer.x, c.outer.y, c.hints.gravity, c.extents);
            let _ = conn.reparent_window(win, self.x.root, x as i16, y as i16);
            // Same stacking slot as the frame, so popups stay above and the order survives.
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .border_width(u32::from(c.orig_border))
                    .sibling(c.frame)
                    .stack_mode(StackMode::BELOW),
            );
            let _ = conn.delete_property(win, a._NET_FRAME_EXTENTS);
            let _ = conn.delete_property(win, a._NET_WM_ALLOWED_ACTIONS);
            if how == Leave::Release {
                let _ = conn.map_window(win);
            } else {
                for p in [a._NET_WM_STATE, a._NET_WM_DESKTOP, a._NFUA_WM_RESTORE, a._NFUA_WM_SNAP] {
                    let _ = conn.delete_property(win, p);
                }
                self.write_wm_state(win, WM_STATE_WITHDRAWN);
            }
            let _ = conn.change_save_set(SetMode::DELETE, win);
        }
        let _ = conn.destroy_window(c.frame);
        let _ = conn.destroy_window(c.grip);
        if how == Leave::Release {
            return;
        }

        self.update_client_list();
        if c.strut.is_some() {
            self.update_struts();
        }
        if self.focus == Some(win) {
            self.focus = None;
            self.focus_next(c.transient_for);
        }
        self.update_fullscreen_active();
        self.restack();
    }

    /// Starting geometry: frame origin plus client size.
    fn initial_geometry(&self, c: &Client, adopt: bool) -> Rect {
        let m = &self.renderer.metrics;
        let e = m.extents(c.decorated(), c.state.maximized());
        let mut r = c.float;
        let covering = c.state.fullscreen || c.state.max_h || c.state.max_v;
        if covering {
            if let Some(r) = self.read_restore(c.win).first() {
                return *r;
            }
        }
        let parent = c.transient_for.and_then(|p| self.clients.get(&p));
        let placed_by_client = adopt || c.hints.positioned || !c.kind.framed();
        if placed_by_client {
            (r.x, r.y) = frame_origin(r.x, r.y, c.hints.gravity, e);
        }
        if !c.kind.framed() {
            if c.kind == WinType::Splash && !c.hints.positioned && !adopt {
                return centred(r.w, r.h, self.workarea_at_pointer());
            }
            return r;
        }
        if let Some(r) = self.recall(c).filter(|_| !adopt) {
            return r;
        }
        let (ow, oh) = e.outer_size(r.w, r.h);
        let area = match (placed_by_client, parent) {
            (true, _) => self.workarea_of(Rect::new(r.x, r.y, ow, oh)),
            (false, Some(p)) => self.workarea_of(p.outer),
            (false, None) => self.workarea_at_pointer(),
        };
        // A client that already covers the screen (adopted maximized, borderless game) has no useful
        // floating size of its own to go back to.
        if covering && c.can_resize() && r.w >= area.w * 9 / 10 && r.h >= area.h * 9 / 10 {
            let (w, h) = e.inner_size(area.w * 3 / 4, area.h * 3 / 4);
            let o = centred(area.w * 3 / 4, area.h * 3 / 4, area);
            return Rect::new(o.x, o.y, w, h);
        }
        if c.decorated() && c.can_resize() && !adopt {
            let (w, h) = e.inner_size(ow.min(area.w), oh.min(area.h));
            (r.w, r.h) = c.hints.constrain(w, h, true);
        }
        let (ow, oh) = e.outer_size(r.w, r.h);
        let mut o = Rect::new(r.x, r.y, ow, oh);
        if !placed_by_client {
            o = match parent {
                Some(p) => clamp_into(centred(ow, oh, p.outer), area),
                None => self.cascade(centred(ow, oh, area), area),
            };
        } else if c.decorated() && (self.monitors.iter().all(|m| m.overlap(o) == 0) || (o.y < area.y && !adopt)) {
            o = clamp_into(o, area);
        }
        Rect::new(o.x, o.y, r.w, r.h)
    }

    /// `_NFUA_WM_RESTORE`: the floating geometry, then for a snapped window the frame it had and the zone.
    fn read_restore(&self, win: Window) -> Vec<Rect> {
        let v = self.x.get32(win, self.x.atoms._NFUA_WM_RESTORE, AtomEnum::CARDINAL, 8);
        v.chunks_exact(4)
            .map(|r| Rect::new(r[0] as i32, r[1] as i32, (r[2] as i32).max(1), (r[3] as i32).max(1)))
            .collect()
    }

    /// Snap zone left by a previous run, unless the window was moved since.
    fn adopted_snap(&self, c: &Client) -> Option<(Rect, Zone)> {
        let &[float, was] = self.read_restore(c.win).as_slice() else { return None };
        let code = self.x.get32(c.win, self.x.atoms._NFUA_WM_SNAP, AtomEnum::CARDINAL, 1);
        let zone = Zone::from_code(*code.first()?)?;
        let e = self.renderer.metrics.extents(c.decorated(), false);
        let (x, y) = frame_origin(c.float.x, c.float.y, c.hints.gravity, e);
        let (w, h) = e.outer_size(c.float.w, c.float.h);
        (c.can_snap() && Rect::new(x, y, w, h) == was).then_some((float, zone))
    }

    /// Geometry this class had when it was last closed, fitted to its monitor as it is now.
    fn recall(&self, c: &Client) -> Option<Rect> {
        if !self.conf.window_memory || c.hints.user_position || !c.memorable() {
            return None;
        }
        // A borderless window that fills its monitor (a game) knows what it wants.
        if !c.wants_frame() && self.monitors.iter().any(|m| c.float.w >= m.w && c.float.h >= m.h) {
            return None;
        }
        let saved = self.memory.get(&memory::key(&c.instance, &c.class, c.wants_frame())?)?;
        let e = self.renderer.metrics.extents(c.decorated(), false);
        let size = if c.can_resize() && !c.hints.user_size { saved } else { c.float };
        let (ow, oh) = e.outer_size(size.w, size.h);
        let area = self.workarea_of(Rect::new(saved.x, saved.y, ow, oh));
        let mut r = memory::fit(Rect::new(saved.x, saved.y, size.w, size.h), e, area);
        if c.can_resize() {
            (r.w, r.h) = c.hints.constrain(r.w, r.h, true);
        } else {
            (r.w, r.h) = (size.w, size.h);
        }
        let (ow, oh) = e.outer_size(r.w, r.h);
        // A second window of the same program steps aside instead of hiding the first.
        let o = self.cascade(Rect::new(r.x, r.y, ow, oh), area);
        Some(Rect::new(o.x, o.y, r.w, r.h))
    }

    /// Note the geometry of a main window while it is neither maximized, fullscreen nor snapped.
    pub fn remember(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        if !self.conf.window_memory || !c.memorable() || !c.is_normal() || self.covers_monitor(c) {
            return;
        }
        if let Some(k) = memory::key(&c.instance, &c.class, c.wants_frame()) {
            self.memory.remember(&k, c.float, Instant::now());
        }
    }

    /// Step down-right while another window already starts at the same spot.
    fn cascade(&self, first: Rect, area: Rect) -> Rect {
        let step = self.renderer.metrics.title;
        let mut r = clamp_into(first, area);
        for _ in 0..self.clients.len() {
            let taken = self.clients.values().any(|c| c.shown && (c.outer.x, c.outer.y) == (r.x, r.y));
            if !taken {
                break;
            }
            let next = clamp_into(Rect { x: r.x + step, y: r.y + step, ..r }, area);
            if next == r {
                break;
            }
            r = next;
        }
        r
    }

    // -----------------------------------------------------------------------------------------
    // Monitors, struts, workarea
    // -----------------------------------------------------------------------------------------

    pub fn monitor_of(&self, outer: Rect) -> usize {
        geom::monitor_for(&self.monitors, outer)
    }

    pub fn workarea_of(&self, outer: Rect) -> Rect {
        self.workarea_in(self.monitors[self.monitor_of(outer)])
    }

    /// What the docks leave of `monitor`.
    fn workarea_in(&self, monitor: Rect) -> Rect {
        geom::workarea(monitor, &self.struts, self.screen.w, self.screen.h)
    }

    fn workarea_at_pointer(&self) -> Rect {
        let p = self.x.conn.query_pointer(self.x.root).ok().and_then(|c| c.reply().ok());
        let (px, py) = p.map_or((0, 0), |p| (i32::from(p.root_x), i32::from(p.root_y)));
        self.workarea_of(Rect::new(px, py, 1, 1))
    }

    /// Whole-desktop workarea as published in `_NET_WORKAREA`.
    pub fn workarea(&self) -> Rect {
        geom::workarea(self.screen, &self.struts, self.screen.w, self.screen.h)
    }

    fn publish_workarea(&self) {
        self.x.publish_geometry(self.screen, self.workarea(), self.desktops);
    }

    /// Recollect struts; re-fit maximized windows when they changed.
    pub fn update_struts(&mut self) {
        let now: Vec<Strut> = self
            .list
            .iter()
            .filter_map(|w| self.clients.get(w))
            .filter(|c| !c.state.hidden)
            .filter_map(|c| c.strut)
            .collect();
        if now != self.struts {
            self.struts = now;
            self.publish_workarea();
            self.refit_all();
        }
    }

    fn refit_all(&mut self) {
        for w in self.list.clone() {
            self.apply_geometry(w, false);
        }
    }

    /// RandR or root size change.
    pub fn screen_changed(&mut self) {
        self.sync.set_refresh(framesync::refresh_interval(&self.x));
        let screen = self.x.screen_rect();
        let monitors = self.x.monitors(screen);
        if screen == self.screen && monitors == self.monitors {
            return;
        }
        self.screen = screen;
        self.monitors = monitors;
        for w in self.list.clone() {
            let strut = self.x.read_strut(w, screen);
            let Some(c) = self.clients.get_mut(&w) else { continue };
            c.strut = strut;
        }
        self.struts.clear();
        self.update_struts();
        self.publish_workarea();
        // Bring floating windows of a vanished monitor back.
        for w in self.list.clone() {
            let c = &self.clients[&w];
            if c.decorated() && self.monitors.iter().all(|m| m.overlap(c.outer) == 0) {
                let o = clamp_into(c.outer, self.workarea_of(c.outer));
                if let Some(c) = self.clients.get_mut(&w) {
                    (c.float.x, c.float.y) = (o.x, o.y);
                }
            }
        }
        self.refit_all();
    }

    // -----------------------------------------------------------------------------------------
    // Geometry
    // -----------------------------------------------------------------------------------------

    /// Outer frame rectangle and extents that the current state asks for.
    fn target(&self, c: &Client) -> (Rect, Extents) {
        let e = self.renderer.metrics.extents(c.decorated(), c.state.maximized());
        let (w, h) = e.outer_size(c.float.w, c.float.h);
        let mut r = Rect::new(c.float.x, c.float.y, w, h);
        if c.state.fullscreen {
            return (self.monitors[self.monitor_of(r)], Extents::NONE);
        }
        if c.state.max_h || c.state.max_v {
            let wa = self.workarea_of(r);
            if c.state.max_h {
                (r.x, r.w) = (wa.x, wa.w);
            }
            if c.state.max_v {
                (r.y, r.h) = (wa.y, wa.h);
            }
        } else if let Some(zone) = c.snap {
            r = zone.fit(self.workarea_of(r), &c.hints, e);
        }
        (r, e)
    }

    /// Bring the server in line with [`Self::target`]. `force` also re-sends unchanged values.
    pub fn apply_geometry(&mut self, win: Window, force: bool) {
        let Some(c) = self.clients.get(&win) else { return };
        let (outer, e) = self.target(c);
        let (old, old_e) = (c.outer, c.extents);
        let (frame, title) = (c.frame, c.title);
        let moved = force || (outer.x, outer.y) != (old.x, old.y);
        let resized = force || (outer.w, outer.h) != (old.w, old.h) || e != old_e;
        let redecorated = force || (e == Extents::NONE) != (old_e == Extents::NONE);
        if !moved && !resized {
            return;
        }
        if resized && e.inner_size(outer.w, outer.h) != old_e.inner_size(old.w, old.h) {
            self.announce_resize(win);
        }
        let conn = &self.x.conn;
        let frame_aux = ConfigureWindowAux::new()
            .x(outer.x)
            .y(outer.y)
            .width(outer.w.max(1) as u32)
            .height(outer.h.max(1) as u32);
        if resized {
            let (cw, ch) = e.inner_size(outer.w, outer.h);
            let client_aux =
                ConfigureWindowAux::new().x(e.left).y(e.top).width(cw as u32).height(ch as u32);
            // Growing: client first, so the frame background never shows where content belongs.
            let grow = outer.w >= old.w && outer.h >= old.h;
            if grow {
                let _ = conn.configure_window(win, &client_aux);
                let _ = conn.configure_window(frame, &frame_aux);
            } else {
                let _ = conn.configure_window(frame, &frame_aux);
                let _ = conn.configure_window(win, &client_aux);
            }
            if e != Extents::NONE {
                let (tx, ty, tw, th) = self.renderer.metrics.title_rect(outer.w, e);
                let aux = ConfigureWindowAux::new().x(tx).y(ty).width(tw as u32).height(th as u32);
                let _ = conn.configure_window(title, &aux);
            }
        } else {
            let _ = conn.configure_window(frame, &frame_aux);
        }
        if redecorated {
            let _ = if e == Extents::NONE { conn.unmap_window(title) } else { conn.map_window(title) };
        }
        if force || e != old_e {
            let v = [e.left as u32, e.right as u32, e.top as u32, e.bottom as u32];
            self.x.set_cardinals(win, self.x.atoms._NET_FRAME_EXTENTS, &v);
        }
        if let Some(c) = self.clients.get_mut(&win) {
            c.outer = outer;
            c.extents = e;
            let inner = c.inner_in_frame();
            if let Some(r) = c.redirect.as_mut() {
                r.placed(&self.x.conn, inner, Instant::now());
            }
            if c.listed || !c.counters.is_empty() {
                self.recheck.insert(win);
            }
            if c.snap.is_some() {
                self.write_restore(win);
            }
        }
        self.update_grip(win);
        if resized {
            self.update_title(win);
            self.update_shape(win);
        }
        if redecorated {
            self.update_border(win);
        }
        self.send_configure(win);
    }

    /// Synthetic ConfigureNotify with root coordinates (ICCCM 4.1.5).
    pub fn send_configure(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let r = c.inner();
        let ev = ConfigureNotifyEvent {
            response_type: CONFIGURE_NOTIFY_EVENT,
            sequence: 0,
            event: win,
            window: win,
            above_sibling: x11rb::NONE,
            x: r.x as i16,
            y: r.y as i16,
            width: r.w as u16,
            height: r.h as u16,
            border_width: 0,
            override_redirect: false,
        };
        let _ = self.x.conn.send_event(false, win, EventMask::STRUCTURE_NOTIFY, ev);
    }

    /// Move / resize on behalf of the client or a pager. Axes owned by maximize or fullscreen are kept.
    pub fn request_geometry(&mut self, win: Window, req: GeomRequest) {
        let Some(c) = self.clients.get(&win) else { return };
        let e = self.renderer.metrics.extents(c.decorated(), c.state.maximized());
        let gravity = req.gravity.unwrap_or(c.hints.gravity);
        let s = c.state;
        // The user's tools take a window out of its snap zone, the client itself does not.
        let unsnap = req.constrain && c.snap.is_some() && !s.fullscreen;
        let mut f = if unsnap { Rect { x: c.outer.x, y: c.outer.y, ..c.inner() } } else { c.float };
        let held = s.fullscreen || (c.snap.is_some() && !unsnap);
        let (free_x, free_y) = (!held && !s.max_h, !held && !s.max_v);
        let (fx, fy) = frame_origin(req.x.unwrap_or(0), req.y.unwrap_or(0), gravity, e);
        if let (Some(_), true) = (req.x, free_x) {
            f.x = fx;
        }
        if let (Some(_), true) = (req.y, free_y) {
            f.y = fy;
        }
        if let (Some(w), true) = (req.w, free_x) {
            f.w = w.clamp(1, geom::MAX_DIM);
        }
        if let (Some(h), true) = (req.h, free_y) {
            f.h = h.clamp(1, geom::MAX_DIM);
        }
        if req.constrain {
            (f.w, f.h) = c.hints.constrain(f.w, f.h, true);
        }
        let changed = unsnap || f != c.float;
        if let Some(c) = self.clients.get_mut(&win) {
            c.float = f;
            if unsnap {
                c.snap = None;
                self.write_restore(win);
            }
        }
        if changed {
            self.apply_geometry(win, false);
        }
        // A request that changes nothing still has to be answered.
        self.send_configure(win);
    }

    // -----------------------------------------------------------------------------------------
    // Shapes (rounded or click-through clients)
    // -----------------------------------------------------------------------------------------

    fn read_shape(&mut self, win: Window) {
        let _ = shape::select_input(&self.x.conn, win, true);
        self.refresh_shape(win);
    }

    /// Re-detect whether `win` has a custom bounding or input shape and mirror it onto the frame.
    pub fn refresh_shape(&mut self, win: Window) {
        let conn = &self.x.conn;
        let ext = shape::query_extents(conn, win).ok().and_then(|c| c.reply().ok());
        let input = shape::get_rectangles(conn, win, SK::INPUT).ok().and_then(|c| c.reply().ok());
        let geo = conn.get_geometry(win).ok().and_then(|c| c.reply().ok());
        let (Some(ext), Some(input), Some(geo)) = (ext, input, geo) else { return };
        let whole = matches!(input.rectangles.as_slice(),
            [r] if r.x <= 0 && r.y <= 0
                && i32::from(r.x) + i32::from(r.width) >= i32::from(geo.width)
                && i32::from(r.y) + i32::from(r.height) >= i32::from(geo.height));
        let shaped = ext.bounding_shaped || !whole;
        let Some(c) = self.clients.get_mut(&win) else { return };
        let was = std::mem::replace(&mut c.shaped, shaped);
        if was != shaped {
            self.update_grip(win);
        }
        let Some(c) = self.clients.get(&win) else { return };
        if was && !shaped {
            for kind in [SK::BOUNDING, SK::INPUT] {
                let _ = shape::mask(&self.x.conn, SO::SET, kind, c.frame, 0, 0, x11rb::NONE);
            }
        }
        self.update_shape(win);
    }

    fn update_shape(&self, win: Window) {
        let Some(c) = self.clients.get(&win).filter(|c| c.shaped) else { return };
        let (conn, e, o) = (&self.x.conn, c.extents, c.outer);
        for kind in [SK::BOUNDING, SK::INPUT] {
            let _ = shape::combine(conn, SO::SET, kind, kind, c.frame, e.left as i16, e.top as i16, win);
            if e == Extents::NONE {
                continue;
            }
            let r = |x: i32, y: i32, w: i32, h: i32| Rectangle {
                x: x as i16, y: y as i16, width: w.max(0) as u16, height: h.max(0) as u16,
            };
            let deco = [
                r(0, 0, o.w, e.top),
                r(0, 0, e.left, o.h),
                r(o.w - e.right, 0, e.right, o.h),
                r(0, o.h - e.bottom, o.w, e.bottom),
            ];
            let _ = shape::rectangles(conn, SO::UNION, kind, ClipOrdering::UNSORTED, c.frame, 0, 0, &deco);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Painting
    // -----------------------------------------------------------------------------------------

    pub fn update_title(&mut self, win: Window) {
        let Some(c) = self.clients.get_mut(&win).filter(|c| c.extents != Extents::NONE) else { return };
        let (_, _, w, h) = self.renderer.metrics.title_rect(c.outer.w, c.extents);
        let of = |b: Option<(Window, Button)>| b.filter(|b| b.0 == win).map(|b| b.1);
        let hung = c.life == Life::Hung;
        let look = TitleLook {
            w,
            h,
            text: frame::format_title(&c.name, hung),
            icon: c.icon.clone(),
            active: c.state.focused,
            hung,
            maximized: c.state.maximized(),
            buttons: buttons_of(c),
            hover: of(self.hover),
            pressed: of(self.pressed),
        };
        if c.painted.as_ref() == Some(&look) {
            return;
        }
        match self.renderer.paint(&self.x.conn, c.title, &look) {
            Ok(()) => c.painted = Some(look),
            Err(e) => debug(&e),
        }
    }

    fn update_border(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let aux = if c.extents == Extents::NONE {
            // Nothing of the frame is ever visible: no background, no flash on map.
            ChangeWindowAttributesAux::new().background_pixmap(BackPixmap::NONE)
        } else {
            let colour = self.renderer.palette.border(c.state.focused);
            ChangeWindowAttributesAux::new().background_pixel(frame::pixel(colour))
        };
        let _ = self.x.conn.change_window_attributes(c.frame, &aux);
        if c.extents != Extents::NONE {
            let _ = self.x.conn.clear_area(false, c.frame, 0, 0, 0, 0);
        }
    }

    /// Theme, font or title height changed.
    pub fn repaint_all(&mut self) {
        for w in self.list.clone() {
            if let Some(c) = self.clients.get_mut(&w) {
                c.painted = None;
            }
            self.update_title(w);
            self.update_border(w);
        }
    }

    pub fn set_hover(&mut self, now: Option<(Window, Button)>) {
        if self.hover == now {
            return;
        }
        let old = std::mem::replace(&mut self.hover, now);
        for (w, _) in old.into_iter().chain(now) {
            self.update_title(w);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Stacking
    // -----------------------------------------------------------------------------------------

    fn ancestors(&self, win: Window) -> Vec<Window> {
        let mut out = Vec::new();
        let mut cur = win;
        while let Some(p) = self.clients.get(&cur).and_then(|c| c.transient_for) {
            if p == win || out.contains(&p) || !self.clients.contains_key(&p) {
                break;
            }
            out.push(p);
            cur = p;
        }
        out
    }

    /// A fullscreen window covers docks unless another window or the shell is being used on the same
    /// monitor.
    fn fullscreen_on_top(&self, c: &Client) -> bool {
        let here = self.monitor_of(c.outer);
        let dock = self.focused_dock.and_then(|d| self.clients.get(&d)).map(|d| d.outer);
        if self.shell_popups.values().copied().chain(dock).any(|r| self.monitor_of(r) == here) {
            return false;
        }
        // With nothing but the wallpaper in focus the window raised last counts as the one in use.
        let used = self.focus.and_then(|f| self.clients.get(&f)).filter(|f| !f.kind.is_shell()).or_else(|| {
            self.raised.iter().rev().filter_map(|w| self.clients.get(w)).find(|o| {
                o.kind.framed() && self.should_show(o) && self.monitor_of(o.outer) == here
            })
        });
        used.is_none_or(|f| {
            f.win == c.win || self.ancestors(f.win).contains(&c.win) || self.monitor_of(f.outer) != here
        })
    }

    /// A window that manages itself appeared. Those of the shell bring the taskbar back over a
    /// fullscreen window while they are open.
    pub fn popup_mapped(&mut self, win: Window) {
        if self.clients.contains_key(&win) || self.frames.contains_key(&win) {
            return;
        }
        if self.x.get32(win, self.x.atoms._NFUA_SHELL_POPUP, AtomEnum::CARDINAL, 1) != [1] {
            return;
        }
        let attrs = self.x.conn.get_window_attributes(win).ok().and_then(|c| c.reply().ok());
        let geo = self.x.conn.get_geometry(win).ok().and_then(|c| c.reply().ok());
        if let (Some(MapState::VIEWABLE), Some(g)) = (attrs.map(|a| a.map_state), geo) {
            let r = Rect::new(g.x.into(), g.y.into(), g.width.into(), g.height.into());
            self.shell_popups.insert(win, r);
            self.restack();
        }
    }

    pub fn popup_gone(&mut self, win: Window) {
        if self.shell_popups.remove(&win).is_some() {
            self.restack();
        }
    }

    /// The keyboard went into a dock, or left it.
    pub fn set_focused_dock(&mut self, dock: Option<Window>) {
        if self.focused_dock != dock {
            self.focused_dock = dock;
            self.restack();
        }
    }

    /// Raise `win` together with its parent and sibling dialogs.
    pub fn raise(&mut self, win: Window) {
        let top = self.ancestors(win).last().copied().unwrap_or(win);
        let (mut group, mut rest): (Vec<Window>, Vec<Window>) =
            self.raised.iter().partition(|&&w| w == top || self.ancestors(w).contains(&top));
        group.retain(|&w| w != win);
        rest.extend(group);
        if self.clients.contains_key(&win) {
            rest.push(win);
        }
        self.raised = rest;
        self.restack();
    }

    pub fn lower(&mut self, win: Window) {
        self.raised.retain(|&w| w != win);
        self.raised.insert(0, win);
        self.restack();
    }

    /// Place `win` directly above or below `sibling` in raise order.
    pub fn stack_beside(&mut self, win: Window, sibling: Window, above: bool) {
        if win == sibling || !self.clients.contains_key(&sibling) {
            return;
        }
        self.raised.retain(|&w| w != win);
        let at = self.raised.iter().position(|&w| w == sibling).unwrap_or(0);
        self.raised.insert(at + usize::from(above), win);
        self.restack();
    }

    /// Push the wanted order to the server, touching only frames that really move. Everything goes
    /// below the ceiling window, so menus, OSDs and the lock screen are never covered.
    pub fn restack(&mut self) {
        let items: Vec<stack::Item> = self
            .raised
            .iter()
            .filter_map(|w| self.clients.get(w))
            .map(|c| stack::Item { win: c.win, layer: c.layer(self.fullscreen_on_top(c)), parent: c.transient_for })
            .collect();
        let new = stack::order(&items);
        if new == self.stacked {
            return;
        }
        for i in stack::changed_span(&self.stacked, &new).rev() {
            // A frame and its resize ring always stay together, the ring below.
            let above = new.get(i + 1).map_or(self.x.check, |w| self.clients[w].grip);
            let c = &self.clients[&new[i]];
            for (w, above) in [(c.frame, above), (c.grip, c.frame)] {
                let aux = ConfigureWindowAux::new().sibling(above).stack_mode(StackMode::BELOW);
                let _ = self.x.conn.configure_window(w, &aux);
            }
        }
        self.x.set_windows(self.x.root, self.x.atoms._NET_CLIENT_LIST_STACKING, &new);
        self.stacked = new;
        if let Some(f) = self.focus {
            self.update_grab(f);
        }
    }

    fn update_client_list(&self) {
        self.x.set_windows(self.x.root, self.x.atoms._NET_CLIENT_LIST, &self.list);
        let live: Vec<Window> = self.stacked.iter().copied().filter(|w| self.clients.contains_key(w)).collect();
        self.x.set_windows(self.x.root, self.x.atoms._NET_CLIENT_LIST_STACKING, &live);
    }

    // -----------------------------------------------------------------------------------------
    // Visibility, desktops, minimize
    // -----------------------------------------------------------------------------------------

    fn should_show(&self, c: &Client) -> bool {
        !c.state.hidden
            && c.on_desktop(self.desktop)
            && !(self.showing_desktop && c.kind.framed())
            && !self.ancestors(c.win).iter().any(|p| self.clients[p].state.hidden)
    }

    /// Map what has to be visible (top first), then unmap the rest, so nothing flashes in between.
    pub fn sync_visibility(&mut self) {
        let order: Vec<Window> = self.raised.iter().rev().copied().collect();
        let (show, hide): (Vec<Window>, Vec<Window>) =
            order.into_iter().partition(|w| self.should_show(&self.clients[w]));
        for w in show {
            let Some(c) = self.clients.get_mut(&w) else { continue };
            if !c.client_mapped {
                c.client_mapped = true;
                let _ = self.x.conn.map_window(w);
            }
            if !c.shown {
                c.shown = true;
                let frame = c.frame;
                self.write_wm_state(w, WM_STATE_NORMAL);
                let _ = self.x.conn.map_window(frame);
                self.update_grip(w);
                self.recheck.insert(w);
            }
        }
        for w in hide {
            self.drop_redirect(w);
            let Some(c) = self.clients.get_mut(&w) else { continue };
            if c.shown {
                c.shown = false;
                let _ = self.x.conn.unmap_window(c.frame);
                self.update_grip(w);
            }
            let Some(c) = self.clients.get_mut(&w) else { continue };
            if c.state.hidden {
                if c.client_mapped {
                    c.client_mapped = false;
                    c.ignore_unmaps += 1;
                    let _ = self.x.conn.unmap_window(w);
                }
                self.write_wm_state(w, WM_STATE_ICONIC);
            } else {
                self.write_wm_state(w, WM_STATE_NORMAL);
            }
        }
        if self.focus.is_some_and(|f| !self.clients.get(&f).is_some_and(|c| c.shown)) {
            self.focus_next(None);
        }
    }

    pub fn minimize(&mut self, win: Window) {
        if self.clients.get(&win).is_some_and(|c| !c.kind.is_shell() && !c.state.hidden) {
            self.set_state(win, |s| s.hidden = true);
        }
    }

    pub fn showing_desktop(&mut self, on: bool) {
        if self.showing_desktop != on {
            self.showing_desktop = on;
            self.x.set_cardinals(self.x.root, self.x.atoms._NET_SHOWING_DESKTOP, &[u32::from(on)]);
            self.sync_visibility();
        }
    }

    pub fn switch_desktop(&mut self, d: u32) {
        if d >= self.desktops || d == self.desktop {
            return;
        }
        self.desktop = d;
        self.x.set_cardinals(self.x.root, self.x.atoms._NET_CURRENT_DESKTOP, &[d]);
        self.showing_desktop(false);
        self.sync_visibility();
        self.update_fullscreen_active();
        // Coming from an empty desktop nothing (or only the wallpaper) holds the focus.
        let idle = self.focus.and_then(|f| self.clients.get(&f)).is_none_or(|c| c.kind.is_shell());
        if idle {
            self.focus_next(None);
        }
    }

    pub fn set_desktop_count(&mut self, n: u32) {
        let n = n.clamp(1, 16);
        if n == self.desktops {
            return;
        }
        self.desktops = n;
        for w in self.list.clone() {
            let Some(c) = self.clients.get_mut(&w) else { continue };
            if c.desktop.is_some_and(|d| d >= n) {
                c.desktop = Some(n - 1);
                self.write_desktop(w);
            }
        }
        self.desktop = self.desktop.min(n - 1);
        self.x.publish_desktops(n, self.desktop);
        self.publish_workarea();
        self.sync_visibility();
        self.update_fullscreen_active();
    }

    /// Move a window and its dialogs to desktop `d` (`None` = all).
    pub fn send_to_desktop(&mut self, win: Window, d: Option<u32>) {
        if d.is_some_and(|d| d >= self.desktops) {
            return;
        }
        for w in self.list.clone() {
            if w != win && !self.ancestors(w).contains(&win) {
                continue;
            }
            if let Some(c) = self.clients.get_mut(&w).filter(|c| !c.kind.is_shell()) {
                c.desktop = d;
                self.write_desktop(w);
            }
        }
        self.sync_visibility();
        self.update_fullscreen_active();
    }

    // -----------------------------------------------------------------------------------------
    // States and properties
    // -----------------------------------------------------------------------------------------

    /// Change `_NET_WM_STATE` through `f` and bring geometry, stacking and visibility in line.
    pub fn set_state(&mut self, win: Window, f: impl FnOnce(&mut State)) {
        self.remember(win);
        let Some(c) = self.clients.get_mut(&win) else { return };
        let old = c.state;
        let mut new = old;
        f(&mut new);
        if !c.can_maximize() {
            // Never start maximizing such a window, but always allow leaving the state.
            new.max_h &= old.max_h;
            new.max_v &= old.max_v;
        }
        if c.kind.is_shell() {
            (new.hidden, new.fullscreen) = (false, false);
        }
        if new.above && new.below {
            (new.above, new.below) = (!old.above, !old.below);
        }
        if new == old {
            return;
        }
        c.state = new;
        if (new.max_h && !old.max_h) || (new.max_v && !old.max_v) {
            c.snap = None;
        }
        if new.fullscreen {
            // Before anything else: a game must never run through an off-screen pixmap.
            self.drop_redirect(win);
        }
        self.write_state(win);
        let geometry = (old.fullscreen, old.max_h, old.max_v) != (new.fullscreen, new.max_h, new.max_v);
        if geometry {
            self.apply_geometry(win, false);
            self.update_title(win);
        }
        if (old.hidden, old.sticky) != (new.hidden, new.sticky) {
            self.update_struts();
            self.sync_visibility();
        }
        if geometry || (old.above, old.below) != (new.above, new.below) {
            self.restack();
        }
        self.update_fullscreen_active();
        self.recheck.insert(win);
    }

    pub fn toggle_maximize(&mut self, win: Window) {
        self.set_state(win, |s| {
            let on = !s.maximized();
            (s.max_h, s.max_v) = (on, on);
        });
    }

    pub fn write_state(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let (conn, a) = (&self.x.conn, &self.x.atoms);
        let _ = conn.change_property32(
            PropMode::REPLACE, win, a._NET_WM_STATE, AtomEnum::ATOM, &c.state.to_atoms(a),
        );
        self.write_restore(win);
    }

    /// Keep what a successor needs to bring the floating geometry and the snap zone back.
    fn write_restore(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let (conn, a) = (&self.x.conn, &self.x.atoms);
        let words = |r: Rect| [r.x as u32, r.y as u32, r.w as u32, r.h as u32];
        match c.snap {
            _ if c.is_normal() => {
                let _ = conn.delete_property(win, a._NFUA_WM_RESTORE);
            }
            Some(_) => self.x.set_cardinals(win, a._NFUA_WM_RESTORE, &[words(c.float), words(c.outer)].concat()),
            None => self.x.set_cardinals(win, a._NFUA_WM_RESTORE, &words(c.float)),
        }
        match c.snap {
            Some(z) => self.x.set_cardinals(win, a._NFUA_WM_SNAP, &[z.code()]),
            None => {
                let _ = conn.delete_property(win, a._NFUA_WM_SNAP);
            }
        }
    }

    fn write_wm_state(&self, win: Window, state: u32) {
        let a = self.x.atoms.WM_STATE;
        let _ = self.x.conn.change_property32(PropMode::REPLACE, win, a, a, &[state, x11rb::NONE]);
    }

    fn write_desktop(&self, win: Window) {
        if let Some(c) = self.clients.get(&win) {
            self.x.set_cardinals(win, self.x.atoms._NET_WM_DESKTOP, &[c.desktop.unwrap_or(ALL_DESKTOPS)]);
        }
    }

    pub fn write_allowed_actions(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let a = &self.x.atoms;
        let mut v = vec![a._NET_WM_ACTION_CLOSE];
        if !c.kind.is_shell() {
            v.extend([
                a._NET_WM_ACTION_MOVE, a._NET_WM_ACTION_FULLSCREEN, a._NET_WM_ACTION_CHANGE_DESKTOP,
                a._NET_WM_ACTION_ABOVE, a._NET_WM_ACTION_BELOW,
            ]);
        }
        if c.can_resize() {
            v.push(a._NET_WM_ACTION_RESIZE);
        }
        if c.can_minimize() {
            v.push(a._NET_WM_ACTION_MINIMIZE);
        }
        if c.can_maximize() {
            v.extend([a._NET_WM_ACTION_MAXIMIZE_HORZ, a._NET_WM_ACTION_MAXIMIZE_VERT]);
        }
        let _ = self.x.conn.change_property32(
            PropMode::REPLACE, win, a._NET_WM_ALLOWED_ACTIONS, AtomEnum::ATOM, &v,
        );
    }

    /// Ask the client to close, or disconnect it when it does not speak `WM_DELETE_WINDOW`.
    ///
    /// The request goes along with a ping. When that stays unanswered the title says so, and closing
    /// once more opens a detached `End Process / Wait` dialog without blocking the WM loop.
    pub fn close(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        if c.life == Life::Hung {
            self.open_hung_dialog(win);
            return;
        }
        if !c.protocols.delete {
            let _ = self.x.conn.kill_client(win);
            return;
        }
        let ping = c.protocols.ping && c.life == Life::Fine;
        let time = self.server_time();
        self.send_protocol(win, self.x.atoms.WM_DELETE_WINDOW, time, [0; 3]);
        if ping {
            self.send_protocol(win, self.x.atoms._NET_WM_PING, time, [win, 0, 0]);
            if let Some(c) = self.clients.get_mut(&win) {
                c.life = Life::Asked(Instant::now());
            }
        }
    }

    fn open_hung_dialog(&mut self, win: Window) {
        let Some(title) = self.clients.get(&win).map(|c| c.name.clone()) else { return };
        let pid = self
            .x
            .get32(win, self.x.atoms._NET_WM_PID, AtomEnum::CARDINAL, 1)
            .first()
            .copied()
            .unwrap_or(0);
        self.hung_dialogs.spawn(win, pid, &title);
    }

    pub fn pong(&mut self, win: Window) {
        self.set_life(win, Life::Fine);
    }

    fn set_life(&mut self, win: Window, life: Life) {
        if let Some(c) = self.clients.get_mut(&win) {
            let old = c.life;
            c.life = life;
            if old != life && (old == Life::Hung || life == Life::Hung) {
                c.painted = None;
            }
            self.update_title(win);
            if old == Life::Hung && life != Life::Hung {
                self.hung_dialogs.dismiss(win);
            }
        }
    }

    fn send_protocol(&self, win: Window, what: u32, time: u32, more: [u32; 3]) {
        let data = [what, time, more[0], more[1], more[2]];
        let ev = ClientMessageEvent::new(32, win, self.x.atoms.WM_PROTOCOLS, data);
        let _ = self.x.conn.send_event(false, win, EventMask::NO_EVENT, ev);
    }

    /// Fresh server timestamp; events read on the way are handled later in order.
    fn server_time(&mut self) -> u32 {
        let queue = &mut self.queue;
        self.x.server_time(&mut |e| queue.push_back(e)).unwrap_or(CURRENT_TIME)
    }

    // -----------------------------------------------------------------------------------------
    // Focus
    // -----------------------------------------------------------------------------------------

    /// Give the keyboard to `win` (or park it on the check window) following the ICCCM input models.
    pub fn set_focus(&mut self, win: Option<Window>) {
        let target = win.and_then(|w| self.clients.get(&w)).filter(|c| c.shown && c.focusable());
        let Some(c) = target else {
            let _ = self.x.conn.set_input_focus(InputFocus::POINTER_ROOT, self.x.check, CURRENT_TIME);
            self.mark_active(None);
            return;
        };
        let (win, input, take) = (c.win, c.input, c.protocols.take_focus);
        if input {
            let _ = self.x.conn.set_input_focus(InputFocus::POINTER_ROOT, win, CURRENT_TIME);
        }
        if take {
            // Toolkits hand this timestamp back to SetInputFocus, so it must be a real one.
            let time = self.server_time();
            self.send_protocol(win, self.x.atoms.WM_TAKE_FOCUS, time, [0; 3]);
        }
        self.mark_active(Some(win));
    }

    /// Record which client is active without touching the server focus.
    pub fn mark_active(&mut self, win: Option<Window>) {
        let old = std::mem::replace(&mut self.focus, win);
        if let Some(w) = win {
            self.mru.retain(|&m| m != w);
            self.mru.push(w);
        }
        if old != win {
            for (w, on) in [(old, false), (win, true)] {
                let Some(c) = w.and_then(|w| self.clients.get_mut(&w)) else { continue };
                c.state.focused = on;
                c.state.attention &= !on;
                let w = c.win;
                self.write_state(w);
                self.update_border(w);
                self.update_title(w);
                self.update_grab(w);
            }
            self.restack(); // fullscreen layering depends on the focus
        }
        self.x.set_windows(self.x.root, self.x.atoms._NET_ACTIVE_WINDOW, &[win.unwrap_or(x11rb::NONE)]);
    }

    /// Focus the best remaining window: `prefer`, then the most recently used one, then the desktop.
    pub fn focus_next(&mut self, prefer: Option<Window>) {
        let ok = |w: &Window| {
            self.clients.get(w).is_some_and(|c| c.shown && c.focusable() && c.kind.takes_focus_on_map())
        };
        let pick = prefer
            .filter(|w| ok(w))
            .or_else(|| self.mru.iter().rev().copied().find(|w| ok(w)))
            .or_else(|| self.stacked.iter().rev().copied().find(|w| ok(w)))
            .or_else(|| {
                let desk = |c: &&Client| c.kind == WinType::Desktop && c.shown && c.focusable();
                self.clients.values().find(desk).map(|c| c.win)
            });
        self.set_focus(pick);
    }

    /// Bring a window to the user: right desktop, not minimized, raised, focused.
    pub fn activate(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let desktop = c.desktop.filter(|_| !c.on_desktop(self.desktop));
        self.showing_desktop(false);
        for w in self.ancestors(win).into_iter().chain([win]) {
            self.set_state(w, |s| s.hidden = false);
        }
        if let Some(d) = desktop {
            self.switch_desktop(d);
        }
        self.raise(win);
        self.set_focus(Some(win));
    }

    /// Install the click-to-focus grab on every window a click should focus or raise.
    pub fn update_grab(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let on_top = || {
            // Own dialogs above do not count, they are raised together with the window.
            self.stacked
                .iter()
                .rev()
                .filter_map(|w| self.clients.get(w))
                .filter(|o| o.shown && o.kind.framed() && !self.ancestors(o.win).contains(&win))
                .find(|o| o.layer(true) <= c.layer(true))
                .is_none_or(|o| o.win == win)
        };
        let want = c.kind.takes_focus_on_click() && !(self.focus == Some(win) && on_top());
        if want == c.grabbed {
            return;
        }
        let conn = &self.x.conn;
        for b in FOCUS_BUTTONS {
            let _ = if want {
                conn.grab_button(
                    false, win, EventMask::BUTTON_PRESS, GrabMode::SYNC, GrabMode::ASYNC,
                    x11rb::NONE, x11rb::NONE, b, ModMask::ANY,
                )
            } else {
                conn.ungrab_button(b, win, ModMask::ANY)
            };
        }
        if let Some(c) = self.clients.get_mut(&win) {
            c.grabbed = want;
        }
    }

    /// Click anywhere on a window.
    pub fn clicked(&mut self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        if !c.kind.takes_focus_on_click() {
            return;
        }
        self.raise(win);
        if self.focus != Some(win) {
            self.set_focus(Some(win));
        }
    }

    pub fn pointer_entered(&mut self, win: Window) {
        let wanted = self.conf.focus_mode == FocusMode::Sloppy
            && self.drag.is_none()
            && self.focus != Some(win)
            && self.clients.get(&win).is_some_and(|c| c.kind.takes_focus_on_map());
        if wanted {
            self.set_focus(Some(win));
        }
    }

    // -----------------------------------------------------------------------------------------
    // Interactive move / resize
    // -----------------------------------------------------------------------------------------

    /// Grab the pointer and start dragging. `button` (1-based) must still be held when given.
    pub fn begin_drag(&mut self, win: Window, op: DragOp, at: (i32, i32), button: Option<u8>) {
        let Some(c) = self.clients.get(&win) else { return };
        let allowed = match op {
            DragOp::Move => !c.state.fullscreen && !c.kind.is_shell(),
            DragOp::Resize(_) => !c.state.fullscreen && !c.state.maximized() && c.can_resize(),
        };
        if !allowed || self.drag.is_some() {
            return;
        }
        let origin = c.float;
        let cursor = match op {
            DragOp::Move => x11rb::NONE,
            DragOp::Resize(e) => self.cursors.cursor_id(&self.x.conn, frame::edge_cursor(e)),
        };
        let conn = &self.x.conn;
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let status = conn
            .grab_pointer(
                false, self.x.root, mask, GrabMode::ASYNC, GrabMode::ASYNC, x11rb::NONE, cursor, CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.status);
        if status != Some(GrabStatus::SUCCESS) {
            return;
        }
        // The button can be up again by the time a client's request arrives: never stick to the pointer.
        if let Some(b) = button.filter(|b| (1..=5).contains(b)) {
            let held = conn
                .query_pointer(self.x.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|p| u16::from(p.mask) & (0x80 << b) != 0);
            if !held {
                let _ = conn.ungrab_pointer(CURRENT_TIME);
                return;
            }
        }
        self.drag = Some(Drag { win, op, start: at, origin, began: false, target: None, magnet: Magnet::default() });
    }

    pub fn drag_motion(&mut self, x: i32, y: i32) {
        let Some(mut d) = self.drag else { return };
        let Some(c) = self.clients.get(&d.win) else { return };
        let threshold = (4.0 * self.renderer.metrics.scale) as i32;
        if !d.began {
            if (x - d.start.0).abs() < threshold && (y - d.start.1).abs() < threshold {
                return;
            }
            d.began = true;
            if c.state.max_h || c.state.max_v || c.snap.is_some() {
                let snapped = c.snap.is_some();
                let (float, outer, inner) = (c.float, c.outer, c.inner());
                d.origin = match d.op {
                    DragOp::Move if snapped => {
                        let (w, _) = c.extents.outer_size(float.w, float.h);
                        let (x, y) = snap::unsnap_origin(d.start.0, outer.y, w);
                        Rect { x, y, ..float }
                    }
                    // Restore under the pointer, keeping its relative place on the title bar.
                    DragOp::Move => {
                        let grab = i64::from(d.start.0 - outer.x) * i64::from(float.w) / i64::from(outer.w.max(1));
                        Rect { x: d.start.0 - grab as i32, y: outer.y, ..float }
                    }
                    DragOp::Resize(_) => Rect::new(outer.x, outer.y, inner.w, inner.h),
                };
                let origin = d.origin;
                if let Some(c) = self.clients.get_mut(&d.win) {
                    c.float = origin;
                    c.snap = None;
                }
                self.set_state(d.win, |s| (s.max_h, s.max_v) = (false, false));
                self.write_restore(d.win);
            }
            self.drag = Some(d);
        }
        let c = &self.clients[&d.win];
        let (dx, dy) = (x - d.start.0, y - d.start.1);
        let m = &self.renderer.metrics;
        let next = match d.op {
            DragOp::Move => {
                let wa = self.workarea_of(Rect::new(x, y, 1, 1));
                let mut r = Rect { x: d.origin.x + dx, y: d.origin.y + dy, ..d.origin };
                if c.decorated() {
                    // The title bar stays reachable: never above the workarea or below its end.
                    r.y = r.y.clamp(wa.y, (wa.bottom() - m.title / 2).max(wa.y));
                }
                if c.is_normal() {
                    let (w, h) = m.extents(c.decorated(), false).outer_size(r.w, r.h);
                    let areas: Vec<Rect> = self.monitors.iter().map(|&a| self.workarea_in(a)).collect();
                    r.x = d.magnet.pull(Rect { w, h, ..r }, &areas, m.px(self.conf.edge_magnet_px));
                }
                r
            }
            DragOp::Resize(e) => e.apply(d.origin, dx, dy, &c.hints, m.min_client(c.decorated())),
        };
        let target = if d.op == DragOp::Move { self.snap_target(c, x, y) } else { None };
        if let Some(c) = self.clients.get_mut(&d.win) {
            c.float = next;
        }
        self.apply_geometry(d.win, false);
        self.drag = Some(Drag { target, ..d });
        if target != d.target {
            self.show_preview(d.win, target, x, y);
        }
    }

    fn snap_target(&self, c: &Client, x: i32, y: i32) -> Option<Target> {
        if !self.conf.edge_snap || !c.can_snap() {
            return None;
        }
        let monitor = *self.monitors.iter().find(|m| m.contains(x, y))?;
        snap::zone_at(x, y, monitor, self.renderer.metrics.scale)
            .filter(|t| *t != Target::Maximize || c.can_maximize())
    }

    fn show_preview(&mut self, win: Window, target: Option<Target>, x: i32, y: i32) {
        let (Some(target), Some(c)) = (target, self.clients.get(&win)) else {
            return self.preview.hide(&self.x.conn);
        };
        let wa = self.workarea_of(Rect::new(x, y, 1, 1));
        let r = match target {
            Target::Maximize => wa,
            Target::Zone(z) => z.fit(wa, &c.hints, c.extents),
        };
        let accent = theme::hex_to_rgb(&theme::current_theme().accent).unwrap_or(self.renderer.palette.border_active);
        self.preview.show(&self.x.conn, self.x.root, r, self.renderer.metrics.scale, frame::pixel(accent));
    }

    /// Stop dragging; the window stays where it is.
    pub fn end_drag(&mut self) {
        if self.drag.take().is_some() {
            self.preview.hide(&self.x.conn);
            let _ = self.x.conn.ungrab_pointer(CURRENT_TIME);
        }
    }

    /// The button was released: stop dragging and fill the snap zone under the pointer, if any.
    pub fn finish_drag(&mut self, x: i32, y: i32) {
        let drag = self.drag;
        self.end_drag();
        let Some(d) = drag.filter(|d| d.began) else { return };
        let Some(target) = d.target else { return self.remember(d.win) };
        let monitor = self.monitor_of(Rect::new(x, y, 1, 1));
        // Un-snapping later gives back the geometry from before this drag.
        if let Some(c) = self.clients.get_mut(&d.win) {
            c.float = d.origin;
        }
        match target {
            Target::Zone(z) => self.snap_to(d.win, z, monitor),
            Target::Maximize => {
                self.move_float(d.win, monitor);
                self.set_state(d.win, |s| (s.max_h, s.max_v) = (true, true));
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Snapping and window keys
    // -----------------------------------------------------------------------------------------

    /// Move the floating geometry to `monitor`, keeping its place relative to the monitor corner.
    fn move_float(&mut self, win: Window, monitor: usize) {
        let Some(c) = self.clients.get(&win) else { return };
        let e = self.renderer.metrics.extents(c.decorated(), false);
        let (w, h) = e.outer_size(c.float.w, c.float.h);
        let outer = Rect::new(c.float.x, c.float.y, w, h);
        let from = self.monitor_of(outer);
        if from == monitor {
            return;
        }
        let (a, b) = (self.monitors[from], self.monitors[monitor]);
        let area = geom::workarea(b, &self.struts, self.screen.w, self.screen.h);
        let o = clamp_into(Rect { x: outer.x - a.x + b.x, y: outer.y - a.y + b.y, ..outer }, area);
        if let Some(c) = self.clients.get_mut(&win) {
            (c.float.x, c.float.y) = (o.x, o.y);
        }
    }

    /// Fill `zone` of `monitor`, remembering the floating geometry.
    pub fn snap_to(&mut self, win: Window, zone: Zone, monitor: usize) {
        if !self.clients.get(&win).is_some_and(Client::can_snap) {
            return;
        }
        self.remember(win);
        self.move_float(win, monitor);
        if let Some(c) = self.clients.get_mut(&win) {
            c.snap = Some(zone);
        }
        self.set_state(win, |s| (s.max_h, s.max_v) = (false, false));
        self.apply_geometry(win, false);
        self.write_restore(win);
    }

    /// Back to the floating geometry from maximized or snapped.
    pub fn restore(&mut self, win: Window) {
        if let Some(c) = self.clients.get_mut(&win).filter(|c| !c.state.fullscreen) {
            c.snap = None;
            self.set_state(win, |s| (s.max_h, s.max_v) = (false, false));
            self.apply_geometry(win, false);
            self.write_restore(win);
        }
    }

    fn snap_key(&mut self, win: Window, dir: Dir) {
        let Some(c) = self.clients.get(&win).filter(|c| c.kind.framed() && !c.state.fullscreen) else { return };
        match snap::step(c.place(), dir) {
            Step::Nothing => {}
            Step::Minimize => {
                if c.can_minimize() {
                    self.minimize(win);
                }
            }
            Step::Restore => self.restore(win),
            Step::Maximize => self.set_state(win, |s| (s.max_h, s.max_v) = (true, true)),
            Step::Zone { zone, shift } => {
                let mut order: Vec<usize> = (0..self.monitors.len()).collect();
                order.sort_by_key(|&i| (self.monitors[i].x, self.monitors[i].y));
                let here = self.monitor_of(c.outer);
                let at = order.iter().position(|&i| i == here).unwrap_or(0) as i32;
                let next = (at + shift).rem_euclid(order.len() as i32) as usize;
                self.snap_to(win, zone, order[next]);
            }
        }
    }

    pub fn run_key(&mut self, action: Action) {
        let win = self.focus.filter(|w| self.clients.get(w).is_some_and(|c| !c.kind.is_shell()));
        match (action, win) {
            (Action::ShowDesktop, _) => self.showing_desktop(!self.showing_desktop),
            (Action::Desktop(n), _) => {
                if let Some(d) = self.desktop.checked_add_signed(n) {
                    self.switch_desktop(d);
                }
            }
            (Action::Close, Some(w)) => self.close(w),
            (Action::Snap(dir), Some(w)) => self.snap_key(w, dir),
            (Action::Menu, Some(w)) => {
                let r = self.clients[&w].inner();
                self.open_menu(w, (r.x, r.y));
            }
            _ => {}
        }
    }

    pub fn open_menu(&mut self, win: Window, at: (i32, i32)) {
        let Some(c) = self.clients.get(&win).filter(|c| c.kind.framed() && !c.state.fullscreen) else { return };
        if self.menu.is_some() || self.drag.is_some() {
            return;
        }
        let can = menu::Can {
            restore: !c.is_normal(),
            minimize: c.can_minimize(),
            maximize: c.can_maximize() && !c.state.maximized(),
            above: c.state.above,
        };
        // The key or click that got us here still holds a grab the menu needs for itself.
        let _ = self.x.conn.ungrab_keyboard(CURRENT_TIME);
        let _ = self.x.conn.ungrab_pointer(CURRENT_TIME);
        let _ = self.x.conn.sync();
        self.menu = menu::Open::start(win, can, at, self.renderer.metrics.scale);
    }

    /// The menu thread is done.
    pub fn menu_done(&mut self) {
        let Some((win, choice)) = self.menu.take().and_then(menu::Open::finish) else { return };
        match choice {
            Choice::Restore => self.restore(win),
            Choice::Minimize => self.minimize(win),
            Choice::Maximize => self.set_state(win, |s| (s.max_h, s.max_v) = (true, true)),
            Choice::Above => self.set_state(win, |s| {
                s.above = !s.above;
                s.below = false;
            }),
            Choice::Close => self.close(win),
        }
    }

    /// Keep the invisible resize ring with its frame, or away when there is nothing to resize.
    pub fn update_grip(&mut self, win: Window) {
        let ring = |c: &Client| self.renderer.metrics.ring_rect(c.outer);
        let Some(c) = self.clients.get(&win) else { return };
        // Maximized frames have no side borders.
        let want = (c.shown && c.extents.left > 0 && c.can_resize() && !c.shaped).then(|| ring(c));
        if want == c.grip_at {
            return;
        }
        let conn = &self.x.conn;
        if let Some(r) = want {
            let aux = ConfigureWindowAux::new().x(r.x).y(r.y).width(r.w as u32).height(r.h as u32);
            let _ = conn.configure_window(c.grip, &aux);
        }
        let _ = match (c.grip_at, want) {
            (None, Some(_)) => conn.map_window(c.grip),
            (Some(_), None) => conn.unmap_window(c.grip),
            _ => conn.no_operation(),
        };
        if let Some(c) = self.clients.get_mut(&win) {
            c.grip_at = want;
        }
    }

    // -----------------------------------------------------------------------------------------
    // Selective compositing
    // -----------------------------------------------------------------------------------------

    /// Only clients with a frame counter can match by their children, so only those are watched.
    pub fn watch_children(&self, win: Window) {
        let Some(c) = self.clients.get(&win) else { return };
        let mut mask = EventMask::PROPERTY_CHANGE | EventMask::FOCUS_CHANGE;
        if !c.counters.is_empty() {
            mask |= EventMask::SUBSTRUCTURE_NOTIFY;
        }
        let _ = self.x.conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().event_mask(mask));
    }

    /// Follow the frame counter of a managed client.
    pub fn watch_frames(&mut self, win: Window) {
        if let Some(c) = self.clients.get(&win) {
            self.sync.watch(&self.x.conn, win, &c.counters, Instant::now());
        }
    }

    /// Follow the frame counter of a window somebody else looks after: a menu, a tooltip, an embedded one.
    pub fn watch_unmanaged(&mut self, win: Window) {
        let setup = self.x.conn.setup();
        let own = win & !setup.resource_id_mask == setup.resource_id_base;
        if !own && !self.clients.contains_key(&win) {
            let counters = self.x.read_counters(win);
            self.sync.watch(&self.x.conn, win, &counters, Instant::now());
        }
    }

    /// A frame counter moved: show the finished frame or let it settle, then decide when the client may go on.
    pub fn counter_moved(&mut self, win: Window, value: i64, now: Instant) {
        let redirect = self.clients.get_mut(&win).and_then(|c| c.redirect.as_mut());
        let redirected = redirect.is_some();
        let shown_by = redirect.and_then(|r| {
            r.counter(&self.x.conn, value, now);
            r.shown_by()
        });
        self.sync.finished(win, value, redirected, shown_by, now);
    }

    /// An undecorated window exactly as large as its monitor: a game in borderless mode.
    fn covers_monitor(&self, c: &Client) -> bool {
        !c.decorated() && self.monitors.contains(&c.outer)
    }

    /// `None` = direct drawing. Otherwise the embedded children that fill the client.
    fn wants_redirect(&self, c: &Client) -> Option<Vec<Window>> {
        let mut facts = Facts {
            shown: c.shown && c.client_mapped,
            normal: c.kind == WinType::Normal,
            fullscreen: c.state.fullscreen || self.covers_monitor(c),
            bypass: c.bypass,
            listed: c.listed,
            sync_counter: !c.counters.is_empty(),
            full_child: true,
        };
        // Children are only looked up when everything else already fits.
        let auto = self.conf.selective_composite_auto;
        if !composite::wanted(auto, facts) {
            return None;
        }
        let r = c.inner();
        let children = self.x.full_children(c.win, (r.w, r.h));
        facts.full_child = !children.is_empty();
        composite::wanted(auto, facts).then_some(children)
    }

    /// Decide again for every client something relevant happened to.
    pub fn settle_redirects(&mut self) {
        for win in std::mem::take(&mut self.recheck) {
            let Some(c) = self.clients.get(&win) else { continue };
            let Some(children) = self.wants_redirect(c) else {
                self.drop_redirect(win);
                continue;
            };
            let new = if c.redirect.is_none() {
                self.engine.engage(&self.x, win, c.frame, c.inner_in_frame(), self.sync.state(win), Instant::now())
            } else {
                None
            };
            if let Some(c) = self.clients.get_mut(&win) {
                c.redirect = new.or(c.redirect.take());
                if let Some(r) = c.redirect.as_mut() {
                    r.set_embedded(!children.is_empty());
                    if r.mode == Mode::Manual && !children.is_empty() {
                        self.x.stop_clears(win, &children);
                    }
                }
            }
        }
    }

    /// Let a client draw straight to the screen again, effective at once.
    pub fn drop_redirect(&mut self, win: Window) {
        if let Some(r) = self.clients.get_mut(&win).and_then(|c| c.redirect.take()) {
            r.release(&self.x.conn);
            let _ = self.x.conn.flush();
        }
    }

    /// Tell a redirected client about the coming resize, so its old frame stays until the new one is
    /// complete.
    fn announce_resize(&mut self, win: Window) {
        let Some(c) = self.clients.get_mut(&win).filter(|c| c.protocols.sync) else { return };
        let Some((v, ext)) = c.redirect.as_mut().and_then(|r| r.resize_request(Instant::now())) else { return };
        let time = self.server_time();
        let data = [v as u32, (v >> 32) as u32, u32::from(ext)];
        self.send_protocol(win, self.x.atoms._NET_WM_SYNC_REQUEST, time, data);
    }

    // -----------------------------------------------------------------------------------------
    // Timers
    // -----------------------------------------------------------------------------------------

    /// Show the Windows-style animated `AppStarting` (arrow + spinner) cursor on the root window
    /// until the next non-shell app window maps or `timeout_ms` elapses (`u32::MAX` clears now).
    pub fn on_app_starting(&mut self, timeout_ms: u32) {
        if timeout_ms == u32::MAX {
            self.clear_app_starting();
            return;
        }
        let ms = if timeout_ms == 0 { 6_000 } else { timeout_ms.clamp(500, 30_000) };
        let deadline = Instant::now() + Duration::from_millis(u64::from(ms));
        let was_active = self.app_starting_until.is_some();
        self.app_starting_until = Some(self.app_starting_until.map_or(deadline, |prev| prev.max(deadline)));
        if !was_active {
            self.cursors.set_root_cursor(&self.x.conn, CursorKind::Progress);
        }
    }

    /// Restore the crisp default arrow on the root window when app startup finishes or times out.
    pub fn clear_app_starting(&mut self) {
        if self.app_starting_until.take().is_some() {
            self.cursors.set_root_cursor(&self.x.conn, CursorKind::Arrow);
        }
    }

    /// When [`Self::tick`] has something to do next.
    pub fn next_deadline(&self) -> Option<Instant> {
        let of_client = |c: &Client| {
            let ping = if let Life::Asked(at) = c.life { Some(at + PING_TIMEOUT) } else { None };
            let frame = c.redirect.as_ref().and_then(|r| r.due());
            ping.into_iter().chain(frame).min()
        };
        self.clients
            .values()
            .filter_map(of_client)
            .chain(self.memory.due())
            .chain(self.sync.due())
            .chain(self.app_starting_until)
            .min()
    }

    pub fn tick(&mut self, now: Instant) {
        if self.app_starting_until.is_some_and(|u| u <= now) {
            self.clear_app_starting();
        }
        let mut hung = Vec::new();
        for c in self.clients.values_mut() {
            if let Some(r) = c.redirect.as_mut() {
                if let Some(serial) = r.tick(&self.x.conn, now) {
                    self.sync.shown(c.win, serial, now);
                }
            }
            if matches!(c.life, Life::Asked(at) if at + PING_TIMEOUT <= now) {
                hung.push(c.win);
            }
        }
        self.sync.answer(&self.x, now);
        for w in hung {
            self.set_life(w, Life::Hung);
        }
        self.hung_dialogs.reap();
        self.memory.save_if_due(now);
    }

    // -----------------------------------------------------------------------------------------
    // Configuration
    // -----------------------------------------------------------------------------------------

    pub fn set_config(&mut self, conf: WmConfig) {
        if conf == self.conf {
            return;
        }
        let old = std::mem::replace(&mut self.conf, conf);
        if old.titlebar_height != self.conf.titlebar_height {
            let scale = self.renderer.metrics.scale;
            self.renderer.set_metrics(Metrics::new(scale, self.conf.titlebar_height));
            self.refit_all();
        }
        self.apply_inputs(
            old.key_bindings != self.conf.key_bindings,
            old.raw_input_hooks != self.conf.raw_input_hooks,
        );
        if old.workspaces != self.conf.workspaces {
            self.set_desktop_count(self.conf.workspaces);
        }
        if old.composite_backend != self.conf.composite_backend {
            self.engine.set_choice(self.conf.composite_backend);
            // Redirected again with the new one when the list below is looked at.
            for w in self.list.clone() {
                self.drop_redirect(w);
            }
        }
        for c in self.clients.values_mut() {
            c.listed = self.conf.wants_composite(&c.instance, &c.class);
        }
        self.recheck.extend(&self.list);
    }

    /// The display scale changed: new decoration sizes, icons and cursors.
    pub fn set_scale(&mut self, scale: f32) {
        let scale = scale.max(1.0);
        if scale == self.renderer.metrics.scale {
            return;
        }
        self.renderer.set_metrics(Metrics::new(scale, self.conf.titlebar_height));
        self.cursors.release(&self.x.conn);
        self.cursors = CursorManager::new(&self.x.conn, self.x.screen, scale);
        if self.app_starting_until.is_some() {
            self.cursors.set_root_cursor(&self.x.conn, CursorKind::Progress);
        } else {
            self.cursors.set_root_arrow(&self.x.conn);
        }
        for w in self.list.clone() {
            self.refresh_icon(w);
        }
        self.refit_all();
        self.repaint_all();
    }

    pub fn refresh_icon(&mut self, win: Window) {
        if let Some(c) = self.clients.get_mut(&win).filter(|c| c.kind.framed()) {
            c.icon = self.x.read_icon(win, self.renderer.metrics.icon as u32).map(Arc::new);
        }
    }

    /// Whether a non-shell, non-hidden fullscreen client is currently on the active desktop.
    pub fn fullscreen_active(&self) -> bool {
        self.fullscreen_active
            .unwrap_or_else(|| has_active_fullscreen(&self.clients, self.desktop))
    }

    /// Publish root `_NFUA_FULLSCREEN_ACTIVE` (`1` or `0`) whenever the fullscreen state changes.
    pub fn update_fullscreen_active(&mut self) {
        let active = has_active_fullscreen(&self.clients, self.desktop);
        if self.fullscreen_active != Some(active) {
            self.fullscreen_active = Some(active);
            self.x
                .set_cardinals(self.x.root, self.x.atoms._NFUA_FULLSCREEN_ACTIVE, &[u32::from(active)]);
        }
    }
}

/// Pure predicate backing root `_NFUA_FULLSCREEN_ACTIVE`: true when any non-shell, non-hidden
/// client on `desktop` has `state.fullscreen == true`.
pub fn has_active_fullscreen(clients: &HashMap<Window, Client>, desktop: u32) -> bool {
    clients.values().any(|c| {
        !c.kind.is_shell() && !c.state.hidden && c.state.fullscreen && c.on_desktop(desktop)
    })
}

pub fn buttons_of(c: &Client) -> Buttons {
    Buttons { minimize: c.can_minimize(), maximize: c.can_maximize() }
}

/// Diagnostics on stderr when `NFUA_WM_DEBUG` is set.
pub fn debug(msg: &str) {
    if std::env::var_os("NFUA_WM_DEBUG").is_some() {
        eprintln!("nfua-wm: {msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Motif, Protocols};
    use crate::geom::SizeHints;

    fn mock_client(win: Window, kind: WinType, desktop: Option<u32>, state: State) -> Client {
        Client {
            win,
            frame: 0,
            title: 0,
            grip: 0,
            grip_at: None,
            kind,
            state,
            motif: Motif::default(),
            hints: SizeHints::default(),
            protocols: Protocols::default(),
            input: true,
            name: String::new(),
            instance: String::new(),
            class: String::new(),
            transient_for: None,
            desktop,
            strut: None,
            float: Rect::default(),
            snap: None,
            outer: Rect::default(),
            extents: Extents::NONE,
            orig_border: 0,
            shown: true,
            client_mapped: true,
            ignore_unmaps: 0,
            grabbed: false,
            shaped: false,
            listed: false,
            counters: Vec::new(),
            bypass: false,
            redirect: None,
            icon: None,
            life: Life::Fine,
            painted: None,
        }
    }

    #[test]
    fn fullscreen_active_tracks_non_shell_visible_clients_on_current_desktop() {
        let mut clients = HashMap::new();
        assert!(!has_active_fullscreen(&clients, 0));

        // Shell windows (desktop / dock) never set fullscreen active.
        clients.insert(
            1,
            mock_client(1, WinType::Desktop, None, State { fullscreen: true, ..State::default() }),
        );
        clients.insert(
            2,
            mock_client(2, WinType::Dock, None, State { fullscreen: true, ..State::default() }),
        );
        assert!(!has_active_fullscreen(&clients, 0));

        // Hidden (minimized) fullscreen client does not count.
        clients.insert(
            3,
            mock_client(
                3,
                WinType::Normal,
                Some(0),
                State { fullscreen: true, hidden: true, ..State::default() },
            ),
        );
        assert!(!has_active_fullscreen(&clients, 0));

        // Fullscreen client on another desktop does not count on desktop 0, but counts on desktop 1.
        clients.insert(
            4,
            mock_client(4, WinType::Normal, Some(1), State { fullscreen: true, ..State::default() }),
        );
        assert!(!has_active_fullscreen(&clients, 0));
        assert!(has_active_fullscreen(&clients, 1));

        // Sticky fullscreen client counts on every desktop.
        clients.insert(
            5,
            mock_client(
                5,
                WinType::Normal,
                Some(2),
                State { fullscreen: true, sticky: true, ..State::default() },
            ),
        );
        assert!(has_active_fullscreen(&clients, 0));
        assert!(has_active_fullscreen(&clients, 3));
    }
}
