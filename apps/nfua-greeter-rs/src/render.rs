//! Zero-flicker banded MIT-SHM + X11 Pixmap renderer and UI layout / hit-testing engine.
//!
//! Draws every view and popup 1:1 with `nfua-greeter/greeter/view.py` + `vendor/lockui.py`,
//! while keeping client RAM under ~12 MB even at full 4K (3840x2160) by rendering through a
//! compact 270-row MIT-SHM band into an offscreen server-side `Pixmap` and presenting with ONE
//! atomic `copy_area` (zero flicker on uncomposited 160 Hz X11!).

use std::collections::HashMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use nfua_common_rs::dialogs;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Gcontext, Pixmap, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::artwork::{
    self, AvatarBitmap, RgbImage,
};
use crate::conf::{GreeterConfig, ShowUsers};
use crate::ldm::{PowerAction, SessionInfo, UserInfo};

pub const WRONG_TEXT: &str = "The password is incorrect. Try again.";
pub const BAND_HEIGHT: u32 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectI {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl RectI {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn right(self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub const fn cx(self) -> f32 {
        self.x as f32 + self.w as f32 * 0.5
    }

    pub const fn cy(self) -> f32 {
        self.y as f32 + self.h as f32 * 0.5
    }

    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewState {
    Lock,
    Signin,
    Busy,
    Wrong,
    Notice,
    Welcome,
    Bye,
}

impl ViewState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lock => "lock",
            Self::Signin => "signin",
            Self::Busy => "busy",
            Self::Wrong => "wrong",
            Self::Notice => "notice",
            Self::Welcome => "welcome",
            Self::Bye => "bye",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMenu {
    None,
    Power,
    Layout,
    Session,
    Accessibility,
}

/// Text selection highlight inside the password / user name field (Ctrl+A).
const SELECTION_RGB: (u8, u8, u8) = (0, 120, 215);

/// Complete greeter UI model (secrets live in `Controller`, never serialized here).
pub struct GreeterModel {
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub cfg: GreeterConfig,

    pub state: ViewState,
    pub slide: f32, // 0.0 = clock curtain down, 1.0 = sign-in visible
    pub users: Vec<UserInfo>,
    pub sel: i32, // 0..users.len(), -1 = "Other user"
    pub manual: bool,

    pub prompt: String,
    pub secret: bool,
    pub dots: usize,
    pub revealed_text: Option<String>, // populated only while reveal-eye is active
    pub text: String,                  // non-secret prompt text (e.g. username)
    pub select_all: bool,              // Ctrl+A: whole field selected (next key replaces it)
    pub message: String,               // PAM message under box
    pub notice: String,                // full notice text with OK button
    pub bye_text: String,

    pub caps: bool,
    pub net_up: bool,
    pub layout_codes: Vec<String>,
    pub layout_items: Vec<(String, String)>, // (short, long)
    pub layout_index: usize,
    pub layout_label: String,

    pub sessions: Vec<SessionInfo>,
    pub session_index: usize,

    pub power_items: Vec<PowerAction>,
    pub open_menu: OpenMenu,

    // Accessibility toggles (live visual effects)
    pub high_contrast: bool,
    pub large_text: bool,

    // Interactive hover / press
    pub hover: Option<String>,
    pub pressed: Option<String>,

    // Fixed clock override for `--demo` / deterministic tests
    pub fixed_time: Option<(u32, u32, u32, u32, u32)>, // (hour, min, wday_0sun, month_1, mday)

    // Last computed hit rectangles (in window physical pixels)
    pub rects: HashMap<String, RectI>,
}

impl GreeterModel {
    pub fn new(width: u32, height: u32, scale: f32, cfg: GreeterConfig) -> Self {
        Self {
            width,
            height,
            scale,
            cfg,
            state: ViewState::Lock,
            slide: 0.0,
            users: Vec::new(),
            sel: 0,
            manual: false,
            prompt: "Password".to_string(),
            secret: true,
            dots: 0,
            revealed_text: None,
            select_all: false,
            text: String::new(),
            message: String::new(),
            notice: String::new(),
            bye_text: String::new(),
            caps: false,
            net_up: true,
            layout_codes: vec!["us".to_string()],
            layout_items: vec![("ENG".to_string(), "English (US)".to_string())],
            layout_index: 0,
            layout_label: "ENG".to_string(),
            sessions: vec![SessionInfo {
                key: "xfce".to_string(),
                name: "Xfce Session".to_string(),
            }],
            session_index: 0,
            power_items: vec![PowerAction::Shutdown, PowerAction::Restart],
            open_menu: OpenMenu::None,
            high_contrast: false,
            large_text: false,
            hover: None,
            pressed: None,
            fixed_time: None,
            rects: HashMap::new(),
        }
    }

    pub fn px(&self, logical: f32) -> i32 {
        (logical * self.scale).round() as i32
    }

    pub fn pxf(&self, logical: f32) -> f32 {
        logical * self.scale
    }

    pub fn font_scale(&self) -> f32 {
        if self.large_text {
            self.scale * 1.15
        } else {
            self.scale
        }
    }

    pub fn current_user(&self) -> (&str, &str, &str) {
        if self.sel >= 0 && (self.sel as usize) < self.users.len() {
            let u = &self.users[self.sel as usize];
            let disp = if u.display_name.is_empty() {
                u.name.as_str()
            } else {
                u.display_name.as_str()
            };
            (u.name.as_str(), disp, u.image.as_str())
        } else {
            ("", "Other user", "")
        }
    }

    pub fn users_shown(&self) -> bool {
        match self.cfg.show_users {
            ShowUsers::Always => true,
            ShowUsers::Never => false,
            ShowUsers::Auto => self.users.len() + usize::from(self.manual) > 1,
        }
    }

    pub fn show_reveal_eye(&self) -> bool {
        self.state == ViewState::Signin && self.secret && self.dots > 0
    }

    /// Recompute all interactive hit rectangles for the current layout (independent of band).
    pub fn recompute_rects(&mut self, text: &mut TextEngine) {
        self.rects.clear();
        if self.slide <= 0.0 {
            return;
        }
        let w = self.width as i32;
        let h = self.height as i32;
        let cx = w / 2;

        let av_sz = self.px(192.0);
        let top = h / 2 - self.px(192.0 + 24.0 + 52.0 + 32.0 + 32.0) / 2 - self.px(24.0);
        let name_top = top + av_sz + self.px(18.0);
        let row = name_top + self.px(56.0) + self.px(28.0);
        let field_w = self.px(264.0);
        let btn = self.px(32.0);
        let x0 = cx - (field_w + btn) / 2;

        match self.state {
            ViewState::Wrong | ViewState::Notice => {
                let msg = if self.state == ViewState::Notice {
                    self.notice.as_str()
                } else if !self.message.is_empty() {
                    self.message.as_str()
                } else {
                    WRONG_TEXT
                };
                let lines = wrap_text(text, msg, 15.0, self.font_scale(), w - self.px(96.0));
                let extra = ((lines.len().saturating_sub(1)) as f32) * self.pxf(22.0);
                let ok_y = row + self.px(32.0) + extra.round() as i32;
                self.rects.insert(
                    "ok".to_string(),
                    RectI::new(cx - self.px(148.0), ok_y, self.px(296.0), btn),
                );
            }
            ViewState::Signin | ViewState::Busy => {
                let field_r = RectI::new(x0, row, field_w, btn);
                let arrow_r = RectI::new(x0 + field_w, row, btn, btn);
                self.rects.insert("field".to_string(), field_r);
                self.rects.insert("arrow".to_string(), arrow_r);
                if self.show_reveal_eye() {
                    let eye_w = self.px(30.0);
                    self.rects.insert(
                        "eye".to_string(),
                        RectI::new(field_r.right() - eye_w, field_r.y, eye_w, field_r.h),
                    );
                }
            }
            _ => {}
        }

        // Bottom-right controls (right-to-left: Power, Accessibility, Session, Network, Layout)
        let y = h - self.px(24.0 + 48.0);
        let mut rx = w - self.px(24.0);
        let bh = self.px(48.0);

        if self.cfg.show_power && !self.power_items.is_empty() {
            let bw = self.px(48.0);
            rx -= bw;
            self.rects.insert("power".to_string(), RectI::new(rx, y, bw, bh));
        }
        {
            let bw = self.px(48.0);
            rx -= bw;
            self.rects.insert("a11y".to_string(), RectI::new(rx, y, bw, bh));
        }
        if !self.sessions.is_empty() {
            let bw = self.px(48.0);
            rx -= bw;
            self.rects.insert("session".to_string(), RectI::new(rx, y, bw, bh));
        }
        if self.cfg.show_network {
            let bw = self.px(48.0);
            rx -= bw;
            self.rects.insert("network".to_string(), RectI::new(rx, y, bw, bh));
        }
        {
            let bw = self.px(56.0);
            rx -= bw;
            self.rects.insert("layout".to_string(), RectI::new(rx, y, bw, bh));
        }

        // Bottom-left user list
        if self.users_shown() {
            let total_rows = self.users.len() + usize::from(self.manual);
            let row_h = self.px(64.0);
            let row_w = self.px(280.0);
            let mut uy = h - self.px(24.0) - row_h * (total_rows as i32);
            for i in 0..self.users.len() {
                self.rects
                    .insert(format!("user:{i}"), RectI::new(self.px(24.0), uy, row_w, row_h));
                uy += row_h;
            }
            if self.manual {
                self.rects
                    .insert("user:other".to_string(), RectI::new(self.px(24.0), uy, row_w, row_h));
            }
        }

        // Open popup menu rects
        match self.open_menu {
            OpenMenu::Power => {
                if let Some(&anchor) = self.rects.get("power") {
                    let ih = self.px(40.0);
                    let mw = self.px(200.0);
                    let pad = self.px(8.0);
                    let mh = ih * (self.power_items.len() as i32) + pad * 2;
                    let mr = RectI::new(anchor.right() - mw, anchor.y - pad - mh, mw, mh);
                    self.rects.insert("menu".to_string(), mr);
                    for (i, act) in self.power_items.iter().enumerate() {
                        let ir = RectI::new(
                            mr.x + self.px(1.0),
                            mr.y + pad + (i as i32) * ih,
                            mw - self.px(2.0),
                            ih,
                        );
                        self.rects.insert(format!("menu:{}", act.label()), ir);
                    }
                }
            }
            OpenMenu::Layout => {
                if let Some(&anchor) = self.rects.get("layout") {
                    let ih = self.px(48.0);
                    let mw = self.px(300.0);
                    let pad = self.px(8.0);
                    let mh = ih * (self.layout_items.len() as i32) + pad * 2;
                    let mx = (anchor.right() - mw).max(self.px(12.0));
                    let mr = RectI::new(mx, anchor.y - pad - mh, mw, mh);
                    self.rects.insert("lmenu".to_string(), mr);
                    for i in 0..self.layout_items.len() {
                        let ir = RectI::new(
                            mr.x + self.px(1.0),
                            mr.y + pad + (i as i32) * ih,
                            mw - self.px(2.0),
                            ih,
                        );
                        self.rects.insert(format!("lmenu:{i}"), ir);
                    }
                }
            }
            OpenMenu::Session => {
                if let Some(&anchor) = self.rects.get("session") {
                    let ih = self.px(42.0);
                    let mw = self.px(260.0);
                    let pad = self.px(8.0);
                    let mh = ih * (self.sessions.len() as i32) + pad * 2;
                    let mx = (anchor.right() - mw).max(self.px(12.0));
                    let mr = RectI::new(mx, anchor.y - pad - mh, mw, mh);
                    self.rects.insert("smenu".to_string(), mr);
                    for i in 0..self.sessions.len() {
                        let ir = RectI::new(
                            mr.x + self.px(1.0),
                            mr.y + pad + (i as i32) * ih,
                            mw - self.px(2.0),
                            ih,
                        );
                        self.rects.insert(format!("smenu:{i}"), ir);
                    }
                }
            }
            OpenMenu::Accessibility => {
                if let Some(&anchor) = self.rects.get("a11y") {
                    let ih = self.px(40.0);
                    let mw = self.px(248.0);
                    let pad = self.px(8.0);
                    let mh = ih * 3 + pad * 2;
                    let mx = (anchor.right() - mw).max(self.px(12.0));
                    let mr = RectI::new(mx, anchor.y - pad - mh, mw, mh);
                    self.rects.insert("amenu".to_string(), mr);
                    for (i, id) in ["high_contrast", "large_text", "smooth_text"].iter().enumerate() {
                        let ir = RectI::new(
                            mr.x + self.px(1.0),
                            mr.y + pad + (i as i32) * ih,
                            mw - self.px(2.0),
                            ih,
                        );
                        self.rects.insert(format!("amenu:{id}"), ir);
                    }
                }
            }
            OpenMenu::None => {}
        }
    }

    /// Hit-test window physical coordinates `(px, py)` (popups take priority over background).
    pub fn hit(&self, px: i32, py: i32) -> Option<String> {
        // 1. Open popup items first
        for (name, r) in &self.rects {
            if (name.starts_with("menu:")
                || name.starts_with("lmenu:")
                || name.starts_with("smenu:")
                || name.starts_with("amenu:"))
                && r.contains(px, py)
            {
                return Some(name.clone());
            }
        }
        // Popup frames swallow clicks inside their border
        for frame in ["menu", "lmenu", "smenu", "amenu"] {
            if let Some(r) = self.rects.get(frame) {
                if r.contains(px, py) {
                    return Some(frame.to_string());
                }
            }
        }
        // 2. Primary form controls (eye, arrow, ok) take priority over corner controls
        for key in ["eye", "arrow", "ok"] {
            if let Some(r) = self.rects.get(key) {
                if r.contains(px, py) {
                    return Some(key.to_string());
                }
            }
        }
        // 3. Corner buttons and user rows
        for (name, r) in &self.rects {
            if matches!(
                name.as_str(),
                "menu" | "lmenu" | "smenu" | "amenu" | "network" | "field" | "eye" | "arrow" | "ok"
            ) {
                continue;
            }
            if r.contains(px, py) {
                return Some(name.clone());
            }
        }
        None
    }

    /// True if `(px, py)` is inside the text input area (used to set `CursorKind::Text`).
    pub fn in_text_field(&self, px: i32, py: i32) -> bool {
        if let Some(eye) = self.rects.get("eye") {
            if eye.contains(px, py) {
                return false;
            }
        }
        self.rects
            .get("field")
            .map(|r| r.contains(px, py))
            .unwrap_or(false)
    }
}

/// Cached compact background layers and circular avatars (acrylic is built lazily on first sign-in!).
pub struct GreeterAssets {
    pub picture: RgbImage,
    signin: Option<RgbImage>,
    screen_w: u32,
    screen_h: u32,
    scale: f32,
    signin_picture: bool,
    avatars: HashMap<(String, u32), AvatarBitmap>,
}

impl GreeterAssets {
    pub fn build(screen_w: u32, screen_h: u32, scale: f32, cfg: &GreeterConfig) -> Self {
        let pic = if !cfg.picture.is_empty() {
            RgbImage::load_wallpaper(Path::new(&cfg.picture), screen_w, screen_h)
                .unwrap_or_else(|| RgbImage::default_picture(384, 216))
        } else {
            RgbImage::default_picture(384, 216)
        };
        Self {
            picture: pic,
            signin: None,
            screen_w,
            screen_h,
            scale,
            signin_picture: cfg.signin_picture,
            avatars: HashMap::new(),
        }
    }

    pub fn signin_bg(&mut self) -> &RgbImage {
        if self.signin.is_none() {
            let bg = if self.signin_picture {
                self.picture
                    .acrylic_blur(self.screen_w, self.screen_h, 60.0 * self.scale)
            } else {
                RgbImage::solid(64, 36, (0, 99, 177))
            };
            self.signin = Some(bg);
        }
        self.signin.as_ref().unwrap()
    }

    pub fn avatar(&mut self, path: &str, size: u32) -> &AvatarBitmap {
        let key = (path.to_string(), size);
        self.avatars
            .entry(key)
            .or_insert_with(|| AvatarBitmap::load(path, size))
    }
}

/// Server-side Pixmap + compact SHM band presenter (zero flicker at full 4K, ~4 MB SHM!).
pub struct BandPresenter {
    pub surf: ShmSurface,
    pub back_pix: Pixmap,
    pub band_pix: Pixmap,
    pub width: u32,
    pub height: u32,
    pub band_h: u32,
    pub depth: u8,
}

impl BandPresenter {
    pub fn new(
        conn: &RustConnection,
        win: Window,
        depth: u8,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let band_h = BAND_HEIGHT.min(height).max(1);
        let back_pix = conn.generate_id().map_err(|e| e.to_string())?;
        let band_pix = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_pixmap(depth, back_pix, win, width as u16, height as u16)
            .map_err(|e| e.to_string())?;
        conn.create_pixmap(depth, band_pix, win, width as u16, band_h as u16)
            .map_err(|e| e.to_string())?;
        let mut surf = ShmSurface::new(conn);
        surf.ensure_size(conn, width, band_h);
        Ok(Self {
            surf,
            back_pix,
            band_pix,
            width,
            height,
            band_h,
            depth,
        })
    }

    /// Render the entire screen strip-by-strip into `back_pix`, then blit atomically to `win`.
    pub fn render_and_present(
        &mut self,
        conn: &RustConnection,
        win: Window,
        gc: Gcontext,
        text: &mut TextEngine,
        model: &mut GreeterModel,
        assets: &mut GreeterAssets,
    ) -> Result<(), String> {
        model.recompute_rects(text);
        let mut y = 0u32;
        while y < self.height {
            let cur_h = (self.height - y).min(self.band_h);
            render_band(&mut self.surf, text, model, assets, y as i32, cur_h as i32);
            self.surf.present(conn, self.band_pix, gc, self.depth)?;
            conn.copy_area(
                self.band_pix,
                self.back_pix,
                gc,
                0,
                0,
                0,
                y as i16,
                self.width as u16,
                cur_h as u16,
            )
            .map_err(|e| e.to_string())?;
            y += cur_h;
        }
        // Single atomic VRAM-to-VRAM present -> zero flicker!
        conn.copy_area(
            self.back_pix,
            win,
            gc,
            0,
            0,
            0,
            0,
            self.width as u16,
            self.height as u16,
        )
        .map_err(|e| e.to_string())?;
        conn.sync().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Render only the backdrop picture (no clock, no sign-in controls) for secondary monitors.
    pub fn render_backdrop_only(
        &mut self,
        conn: &RustConnection,
        win: Window,
        gc: Gcontext,
        assets: &GreeterAssets,
        high_contrast: bool,
    ) -> Result<(), String> {
        let mut y = 0u32;
        while y < self.height {
            let cur_h = (self.height - y).min(self.band_h);
            if high_contrast {
                self.surf.clear((0, 0, 0));
            } else {
                assets.picture.blit_band_bgra(
                    &mut self.surf,
                    self.width,
                    self.height,
                    y as i32,
                    cur_h as i32,
                    0,
                    self.height as i32,
                );
            }
            self.surf.present(conn, self.band_pix, gc, self.depth)?;
            conn.copy_area(
                self.band_pix,
                self.back_pix,
                gc,
                0,
                0,
                0,
                y as i16,
                self.width as u16,
                cur_h as u16,
            )
            .map_err(|e| e.to_string())?;
            y += cur_h;
        }
        conn.copy_area(
            self.back_pix,
            win,
            gc,
            0,
            0,
            0,
            0,
            self.width as u16,
            self.height as u16,
        )
        .map_err(|e| e.to_string())?;
        conn.sync().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Resize the offscreen pixmaps and SHM band surface when moving between monitors of different sizes.
    pub fn resize(
        &mut self,
        conn: &RustConnection,
        win: Window,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        if self.width == width && self.height == height {
            return Ok(());
        }
        let next = Self::new(conn, win, self.depth, width, height)?;
        self.release(conn);
        *self = next;
        Ok(())
    }

    /// Fast expose repaint directly from `back_pix` (0.05 ms, zero re-rendering).
    pub fn repaint_expose(
        &self,
        conn: &RustConnection,
        win: Window,
        gc: Gcontext,
        x: i16,
        y: i16,
        w: u16,
        h: u16,
    ) {
        let _ = conn.copy_area(self.back_pix, win, gc, x, y, x, y, w, h);
        let _ = conn.flush();
    }

    /// Render full-resolution PNG via banded SHM pass and encode with `image::codecs::png::PngEncoder`.
    pub fn save_png_banded(
        &mut self,
        path: &Path,
        text: &mut TextEngine,
        model: &mut GreeterModel,
        assets: &mut GreeterAssets,
    ) -> Result<(), String> {
        model.recompute_rects(text);
        let mut rgb = vec![0u8; (self.width as usize) * (self.height as usize) * 3];
        let stride_src = (self.width as usize) * 4;
        let stride_dst = (self.width as usize) * 3;
        let mut y = 0u32;
        while y < self.height {
            let cur_h = (self.height - y).min(self.band_h);
            render_band(&mut self.surf, text, model, assets, y as i32, cur_h as i32);
            let src = self.surf.pixels();
            for r in 0..cur_h as usize {
                let srow = &src[r * stride_src..(r + 1) * stride_src];
                let dy = (y as usize) + r;
                let drow = &mut rgb[dy * stride_dst..(dy + 1) * stride_dst];
                for (s, d) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(3)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                }
            }
            y += cur_h;
        }
        let file = File::create(path).map_err(|e| e.to_string())?;
        let enc = PngEncoder::new(BufWriter::new(file));
        enc.write_image(&rgb, self.width, self.height, ExtendedColorType::Rgb8)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn release(&mut self, conn: &RustConnection) {
        self.surf.release(conn);
        let _ = conn.free_pixmap(self.back_pix);
        let _ = conn.free_pixmap(self.band_pix);
    }
}

// ---------------------------------------------------------------------------
// Band rendering implementation
// ---------------------------------------------------------------------------

pub fn render_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    assets: &mut GreeterAssets,
    band_y: i32,
    cur_h: i32,
) {
    let w = model.width;
    let h = model.height;
    let e = model.slide.clamp(0.0, 1.0);

    // Ensure TextEngine mode matches config
    text.set_mode(if model.cfg.smooth_text {
        TextMode::Smooth
    } else {
        TextMode::HardPixel
    });

    // 1. Sign-in layer (blurred acrylic + controls) whenever slide > 0
    if e > 0.0 {
        if model.high_contrast {
            surf.clear((0, 0, 0));
        } else {
            assets
                .signin_bg()
                .blit_band_bgra(surf, w, h, band_y, cur_h, 0, h as i32);
        }
        let op = ((e * 1.3).min(1.0) * 255.0).round() as u8;
        paint_signin_band(surf, text, model, assets, band_y, op);
    }

    // 2. Clock curtain layer whenever slide < 1 (translates upward by -round(e * h))
    if e < 1.0 {
        let y_shift = -((e * (h as f32)).round() as i32);
        let curtain_bottom = (h as i32) + y_shift;
        if band_y < curtain_bottom {
            if model.high_contrast {
                surf.fill_rect(0, 0, w as i32, (curtain_bottom - band_y).min(cur_h), (0, 0, 0));
            } else {
                assets.picture.blit_band_bgra(
                    surf,
                    w,
                    h,
                    band_y,
                    cur_h,
                    y_shift,
                    curtain_bottom,
                );
            }
            paint_lock_curtain_band(surf, text, model, band_y, y_shift);
        }
    }

    // 3. Canonical strict 90-degree sharp 3x3 NFUA emblem + subtle wordmark (top-left)
    paint_nfua_brand_band(surf, text, model, band_y);
}

fn paint_nfua_brand_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
) {
    let lx = model.px(28.0);
    let ly = model.px(24.0);
    let lsz = model.px(26.0);
    if ly + lsz + model.px(8.0) < band_y || ly > band_y + surf.height() as i32 {
        return;
    }
    // NFUA 3x3 Logo Rule #1: strictly use `dialogs::draw_nfua_logo_3x3` (90-deg sharp corners, rx=0!)
    dialogs::draw_nfua_logo_3x3(surf, lx, ly - band_y, lsz);
    let fs = 14.0;
    let (asc, desc, _) = text.line_metrics(fs, model.font_scale(), FontRole::UiBold);
    let text_base = ly + (lsz + asc - desc) / 2;
    draw_shadow_text(
        surf,
        text,
        lx + lsz + model.px(10.0),
        text_base - band_y,
        model.width as i32,
        "NFUA OS",
        fs,
        model.font_scale(),
        FontRole::UiBold,
        (232, 242, 252),
        model.scale,
    );
}

fn paint_lock_curtain_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
    y_shift: i32,
) {
    let w = model.width as i32;
    let h = model.height as i32;
    let bh = surf.height() as i32;
    let bottom_zone_top = h - model.px(320.0) + y_shift;
    let bottom_zone_bot = h + y_shift;
    if bottom_zone_bot <= band_y || bottom_zone_top >= band_y + bh {
        return;
    }
    let (time_str, ampm, date_str) = format_clock_date(model.cfg.clock_24h, model.fixed_time);

    let left = model.px(48.0);
    let fscale = model.font_scale();
    let date_base = h - model.px(98.0) + y_shift;
    let (d_asc, _, _) = text.line_metrics(40.0, fscale, FontRole::UiRegular);
    let time_base = if model.cfg.show_date {
        date_base - d_asc - model.px(12.0)
    } else {
        date_base
    };

    // Draw date
    if model.cfg.show_date {
        draw_shadow_text(
            surf,
            text,
            left + model.px(4.0),
            date_base - band_y,
            w,
            &date_str,
            40.0,
            fscale,
            FontRole::UiRegular,
            (255, 255, 255),
            model.scale,
        );
    }

    // Draw huge crisp time
    let tw = draw_shadow_text(
        surf,
        text,
        left,
        time_base - band_y,
        w,
        &time_str,
        120.0,
        fscale,
        FontRole::UiRegular,
        (255, 255, 255),
        model.scale,
    );

    if let Some(ap) = ampm {
        draw_shadow_text(
            surf,
            text,
            left + tw + model.px(10.0),
            time_base - band_y,
            w,
            ap,
            40.0,
            fscale,
            FontRole::UiRegular,
            (255, 255, 255),
            model.scale,
        );
    }

    if model.cfg.show_network {
        let bx = w - model.px(24.0 + 48.0);
        let by = h - model.px(24.0 + 48.0) + y_shift;
        let r = RectI::new(bx, by, model.px(48.0), model.px(48.0));
        artwork::draw_network_glyph(surf, r.cx(), r.cy(), model.scale, model.net_up, band_y, 255);
    }
}

fn paint_signin_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    assets: &mut GreeterAssets,
    band_y: i32,
    opacity: u8,
) {
    let w = model.width as i32;
    let h = model.height as i32;
    let cx = w / 2;
    let fscale = model.font_scale();

    let (_, disp_name, avatar_path) = model.current_user();
    let av_sz = model.px(192.0) as u32;
    let top = h / 2 - model.px(192.0 + 24.0 + 52.0 + 32.0 + 32.0) / 2 - model.px(24.0);
    let av_x = cx - (av_sz as i32) / 2;
    let bh = surf.height() as i32;
    if top < band_y + bh && top + (av_sz as i32) > band_y {
        let av = assets.avatar(avatar_path, av_sz);
        av.blit_band(surf, av_x, top, band_y, opacity);
    }

    // Username centered below avatar
    let name_top = top + (av_sz as i32) + model.px(18.0);
    if name_top < band_y + bh && name_top + model.px(64.0) > band_y {
        let (na, nd, _) = text.line_metrics(40.0, fscale, FontRole::UiRegular);
        let nw = text.measure_width(disp_name, 40.0, fscale, FontRole::UiRegular);
        let name_base = name_top + (model.px(56.0) + na - nd) / 2;
        surf.draw_text(
            text,
            cx - nw / 2,
            name_base - band_y,
            w,
            disp_name,
            40.0,
            fscale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
    }

    let row = name_top + model.px(56.0) + model.px(28.0);
    let field_w = model.px(264.0);
    let btn = model.px(32.0);
    let x0 = cx - (field_w + btn) / 2;

    // Band-cull central interactive region (row - 16 .. row + 260)
    if row - model.px(16.0) < band_y + bh && row + model.px(260.0) > band_y {
        match model.state {
            ViewState::Wrong | ViewState::Notice => {
                let msg = if model.state == ViewState::Notice {
                    model.notice.as_str()
                } else if !model.message.is_empty() {
                    model.message.as_str()
                } else {
                    WRONG_TEXT
                };
                paint_notice_band(surf, text, model, cx, row, msg, band_y, opacity);
            }
            ViewState::Welcome | ViewState::Bye => {
                let label = if model.state == ViewState::Welcome {
                    "Welcome"
                } else {
                    model.bye_text.as_str()
                };
                let (wa, wd, _) = text.line_metrics(28.0, fscale, FontRole::UiRegular);
                let lw = text.measure_width(label, 28.0, fscale, FontRole::UiRegular);
                let base = row - model.px(6.0) + (model.px(44.0) + wa - wd) / 2;
                surf.draw_text(
                    text,
                    cx - lw / 2,
                    base - band_y,
                    w,
                    label,
                    28.0,
                    fscale,
                    FontRole::UiRegular,
                    (255, 255, 255),
                );
            }
            _ => {
                let field = RectI::new(x0, row, field_w, btn);
                let arrow = RectI::new(x0 + field_w, row, btn, btn);
                paint_field_band(surf, text, model, field, arrow, band_y, opacity);
                if !model.message.is_empty() {
                    let lines = wrap_text(text, &model.message, 15.0, fscale, w - model.px(96.0));
                    let (ma, _, mlh) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
                    let mut ly = row + btn + model.px(36.0) + ma;
                    for ln in lines.iter().take(4) {
                        let lw = text.measure_width(ln, 15.0, fscale, FontRole::UiRegular);
                        surf.draw_text(
                            text,
                            cx - lw / 2,
                            ly - band_y,
                            w - model.px(48.0),
                            ln,
                            15.0,
                            fscale,
                            FontRole::UiRegular,
                            (255, 255, 255),
                        );
                        ly += mlh.max(model.px(22.0));
                    }
                }
            }
        }
    }

    // Bottom-right controls: Power, Accessibility, Session, Network, Layout
    paint_bottom_right_band(surf, text, model, band_y, opacity);

    // Bottom-left user switcher
    if model.users_shown() {
        paint_users_band(surf, text, model, assets, band_y, opacity);
    }

    // Active popup menu (drawn last so it floats cleanly above all controls)
    match model.open_menu {
        OpenMenu::Power => paint_power_menu_band(surf, text, model, band_y),
        OpenMenu::Layout => paint_layout_menu_band(surf, text, model, band_y),
        OpenMenu::Session => paint_session_menu_band(surf, text, model, band_y),
        OpenMenu::Accessibility => paint_a11y_menu_band(surf, text, model, band_y),
        OpenMenu::None => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_field_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    field: RectI,
    arrow: RectI,
    band_y: i32,
    opacity: u8,
) {
    let busy = model.state == ViewState::Busy;
    let fscale = model.font_scale();
    let fy = field.y - band_y;

    // Field background
    if model.high_contrast {
        surf.fill_rect(field.x, fy, field.w, field.h, (0, 0, 0));
        surf.stroke_rect(field.x, fy, field.w, field.h, model.px(2.0).max(2), (255, 255, 255));
    } else {
        let fa = if busy { 150 } else { 242 };
        let eff_a = ((fa as u32 * opacity as u32) / 255) as u8;
        surf.blend_rect(field.x, fy, field.w, field.h, (255, 255, 255), eff_a);
    }

    // Submit arrow button background
    let arr_a = if model.pressed.as_deref() == Some("arrow") {
        110
    } else if model.hover.as_deref() == Some("arrow") {
        90
    } else {
        60
    };
    if model.high_contrast {
        let bg = if model.hover.as_deref() == Some("arrow") {
            (0, 120, 215)
        } else {
            (32, 32, 32)
        };
        surf.fill_rect(arrow.x, fy, arrow.w, arrow.h, bg);
        surf.stroke_rect(arrow.x, fy, arrow.w, arrow.h, model.px(2.0).max(2), (255, 255, 255));
    } else {
        let eff_a = ((arr_a as u32 * opacity as u32) / 255) as u8;
        surf.blend_rect(arrow.x, fy, arrow.w, arrow.h, (255, 255, 255), eff_a);
    }
    artwork::draw_submit_arrow(surf, arrow.cx(), arrow.cy(), model.scale, band_y, opacity);

    // Reveal-eye button inside right edge of password field
    let show_eye = model.show_reveal_eye();
    let right_margin = if show_eye { model.px(32.0) } else { model.px(10.0) };
    if show_eye {
        if let Some(&er) = model.rects.get("eye") {
            if model.hover.as_deref() == Some("eye") {
                let ha = if model.pressed.as_deref() == Some("eye") {
                    44
                } else {
                    24
                };
                surf.blend_rect(er.x, er.y - band_y, er.w, er.h, (0, 0, 0), ha);
            }
            let eye_col = if model.revealed_text.is_some() {
                (0, 120, 215)
            } else if model.high_contrast {
                (255, 255, 0)
            } else {
                (45, 45, 45)
            };
            artwork::draw_reveal_eye(
                surf,
                er.cx(),
                er.cy(),
                model.scale,
                model.revealed_text.is_some(),
                band_y,
                eye_col,
                opacity,
            );
        }
    }

    let pad = model.px(10.0);
    let ink = if model.high_contrast {
        (255, 255, 255)
    } else {
        (0, 0, 0)
    };
    let placeholder_col = if model.high_contrast {
        (200, 200, 200)
    } else {
        (109, 109, 109)
    };
    let (pa, pd, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let text_base = field.y + (field.h + pa - pd) / 2;
    let avail_w = (field.w - pad - right_margin).max(16);

    let has_content = (model.secret && model.dots > 0) || (!model.secret && !model.text.is_empty());
    let selected = model.select_all && has_content;
    let sel_ink = if selected { (255, 255, 255) } else { ink };
    let sel_h = model.px(22.0).min(field.h);
    let sel_y = field.y + (field.h - sel_h) / 2 - band_y;

    let caret_x: i32;
    if model.secret && model.dots > 0 {
        if let Some(ref plain) = model.revealed_text {
            let shown = elide_left(text, plain, 15.0, fscale, avail_w);
            if selected {
                let sw = text.measure_width(&shown, 15.0, fscale, FontRole::UiRegular);
                surf.fill_rect(field.x + pad, sel_y, sw.min(avail_w), sel_h, SELECTION_RGB);
            }
            let tw = surf.draw_text(
                text,
                field.x + pad,
                text_base - band_y,
                field.x + pad + avail_w,
                &shown,
                15.0,
                fscale,
                FontRole::UiRegular,
                sel_ink,
            );
            caret_x = field.x + pad + tw + model.px(1.0);
        } else {
            let d = model.pxf(7.0);
            let pitch = model.pxf(10.0);
            let max_dots = ((avail_w as f32) / pitch).floor().max(1.0) as usize;
            let n = model.dots.min(max_dots);
            let cy = field.cy();
            if selected {
                let sw = ((n as f32) * pitch).round() as i32;
                surf.fill_rect(field.x + pad - model.px(1.0), sel_y, sw, sel_h, SELECTION_RGB);
            }
            for i in 0..n {
                let dcx = field.x as f32 + pad as f32 + (i as f32) * pitch + d * 0.5;
                artwork::draw_aa_circle(surf, dcx, cy, d * 0.5, band_y, sel_ink, opacity);
            }
            caret_x = (field.x as f32 + pad as f32 + (n as f32) * pitch + model.pxf(1.0)).round() as i32;
        }
    } else if !model.secret && !model.text.is_empty() {
        let shown = elide_left(text, &model.text, 15.0, fscale, avail_w);
        if selected {
            let sw = text.measure_width(&shown, 15.0, fscale, FontRole::UiRegular);
            surf.fill_rect(field.x + pad, sel_y, sw.min(avail_w), sel_h, SELECTION_RGB);
        }
        let tw = surf.draw_text(
            text,
            field.x + pad,
            text_base - band_y,
            field.x + pad + avail_w,
            &shown,
            15.0,
            fscale,
            FontRole::UiRegular,
            sel_ink,
        );
        caret_x = field.x + pad + tw + model.px(1.0);
    } else {
        surf.draw_text(
            text,
            field.x + pad,
            text_base - band_y,
            field.right() - pad,
            &model.prompt,
            15.0,
            fscale,
            FontRole::UiRegular,
            placeholder_col,
        );
        caret_x = field.x + pad;
    }

    // Crisp caret
    if !busy {
        let cw = model.scale.round().max(1.0) as i32;
        let ch = model.px(18.0);
        let cy0 = field.y + (field.h - ch) / 2;
        surf.fill_rect(caret_x, cy0 - band_y, cw, ch, ink);
    }

    // Caps Lock warning tooltip below field (exact 1:1 with lockui.py::paint_tooltip)
    if model.caps && model.secret {
        paint_tooltip_band(
            surf,
            text,
            model,
            field.x,
            field.bottom() + model.px(6.0),
            "Caps Lock is on",
            band_y,
        );
    }
}

fn paint_tooltip_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    x: i32,
    y: i32,
    label: &str,
    band_y: i32,
) {
    let fscale = model.font_scale();
    let (asc, desc, lh) = text.line_metrics(12.0, fscale, FontRole::UiRegular);
    let tw = text.measure_width(label, 12.0, fscale, FontRole::UiRegular);
    let pad_x = model.px(8.0);
    let pad_y = model.px(5.0);
    let rw = tw + pad_x * 2;
    let rh = lh + pad_y * 2;
    let ly = y - band_y;
    let bdr = model.px(1.0).max(1);
    surf.fill_rect(x, ly, rw, rh, (242, 242, 242));
    surf.stroke_rect(x, ly, rw, rh, bdr, (118, 118, 118));
    let base = y + (rh + asc - desc) / 2;
    surf.draw_text(
        text,
        x + pad_x,
        base - band_y,
        x + rw,
        label,
        12.0,
        fscale,
        FontRole::UiRegular,
        (0, 0, 0),
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_notice_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    cx: i32,
    row: i32,
    msg: &str,
    band_y: i32,
    opacity: u8,
) {
    let w = model.width as i32;
    let fscale = model.font_scale();
    let lines = wrap_text(text, msg, 15.0, fscale, w - model.px(96.0));
    let (ma, md, mlh) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let step = mlh.max(model.px(22.0));
    let mut ly = row - model.px(8.0) + ma;
    for ln in &lines {
        let lw = text.measure_width(ln, 15.0, fscale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cx - lw / 2,
            ly - band_y,
            w - model.px(48.0),
            ln,
            15.0,
            fscale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
        ly += step;
    }
    if let Some(&b) = model.rects.get("ok") {
        let by = b.y - band_y;
        let fill_a = if model.pressed.as_deref() == Some("ok") {
            90
        } else if model.hover.as_deref() == Some("ok") {
            70
        } else {
            50
        };
        let eff_a = ((fill_a as u32 * opacity as u32) / 255) as u8;
        surf.blend_rect(b.x, by, b.w, b.h, (255, 255, 255), eff_a);
        let bdr = model.px(2.0).max(2);
        let ba = ((200u32 * opacity as u32) / 255) as u8;
        surf.blend_rect(b.x, by, b.w, bdr, (255, 255, 255), ba);
        surf.blend_rect(b.x, by + b.h - bdr, b.w, bdr, (255, 255, 255), ba);
        surf.blend_rect(b.x, by + bdr, bdr, b.h - 2 * bdr, (255, 255, 255), ba);
        surf.blend_rect(b.x + b.w - bdr, by + bdr, bdr, b.h - 2 * bdr, (255, 255, 255), ba);
        let ow = text.measure_width("OK", 15.0, fscale, FontRole::UiRegular);
        let base = b.y + (b.h + ma - md) / 2;
        surf.draw_text(
            text,
            b.x + (b.w - ow) / 2,
            base - band_y,
            b.right(),
            "OK",
            15.0,
            fscale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
    }
}

fn paint_bottom_right_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
    opacity: u8,
) {
    let h = model.height as i32;
    let bh = surf.height() as i32;
    if h - model.px(80.0) >= band_y + bh {
        return;
    }
    let fscale = model.font_scale();

    let hover_tile = |surf: &mut ShmSurface, r: RectI, name: &str| {
        if model.hover.as_deref() == Some(name) {
            let a = if model.pressed.as_deref() == Some(name) {
                60
            } else {
                40
            };
            surf.blend_rect(r.x, r.y - band_y, r.w, r.h, (255, 255, 255), a);
        }
    };

    if let Some(&r) = model.rects.get("power") {
        hover_tile(surf, r, "power");
        artwork::draw_power_glyph(surf, r.cx(), r.cy(), model.scale, band_y, opacity);
    }
    if let Some(&r) = model.rects.get("a11y") {
        hover_tile(surf, r, "a11y");
        artwork::draw_accessibility_glyph(surf, r.cx(), r.cy(), model.scale, band_y, opacity);
    }
    if let Some(&r) = model.rects.get("session") {
        hover_tile(surf, r, "session");
        artwork::draw_session_glyph(surf, r.cx(), r.cy(), model.scale, band_y, opacity);
    }
    if let Some(&r) = model.rects.get("network") {
        artwork::draw_network_glyph(surf, r.cx(), r.cy(), model.scale, model.net_up, band_y, opacity);
    }
    if let Some(&r) = model.rects.get("layout") {
        hover_tile(surf, r, "layout");
        let (la, ld, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
        let lw = text.measure_width(&model.layout_label, 15.0, fscale, FontRole::UiRegular);
        let base = r.y + (r.h + la - ld) / 2;
        surf.draw_text(
            text,
            r.x + (r.w - lw) / 2,
            base - band_y,
            r.right(),
            &model.layout_label,
            15.0,
            fscale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
    }
}

fn paint_users_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    assets: &mut GreeterAssets,
    band_y: i32,
    opacity: u8,
) {
    let fscale = model.font_scale();
    let av_sz = model.px(48.0) as u32;
    let (a15, d15, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let (a12, d12, _) = text.line_metrics(12.0, fscale, FontRole::UiRegular);

    let mut rows: Vec<(String, String, String, bool)> = model
        .users
        .iter()
        .enumerate()
        .map(|(i, u)| {
            let label = if u.display_name.is_empty() {
                u.name.clone()
            } else {
                u.display_name.clone()
            };
            (format!("user:{i}"), u.image.clone(), label, u.logged_in)
        })
        .collect();
    if model.manual {
        rows.push((
            "user:other".to_string(),
            String::new(),
            "Other user".to_string(),
            false,
        ));
    }

    let selected_key = if model.sel >= 0 {
        format!("user:{}", model.sel)
    } else {
        "user:other".to_string()
    };

    for (key, img, label, signed_in) in rows {
        let Some(&r) = model.rects.get(&key) else {
            continue;
        };
        if r.bottom() < band_y || r.y > band_y + surf.height() as i32 {
            continue;
        }
        if key == selected_key {
            surf.blend_rect(r.x, r.y - band_y, r.w, r.h, (255, 255, 255), 50);
        } else if model.hover.as_deref() == Some(key.as_str()) {
            let a = if model.pressed.as_deref() == Some(key.as_str()) {
                60
            } else {
                40
            };
            surf.blend_rect(r.x, r.y - band_y, r.w, r.h, (255, 255, 255), a);
        }
        {
            let av = assets.avatar(&img, av_sz);
            av.blit_band(surf, r.x + model.px(8.0), r.y + model.px(8.0), band_y, opacity);
        }
        let tx = r.x + model.px(68.0);
        let clip_x = r.right() - model.px(8.0);
        if signed_in {
            let base1 = r.y + (r.h - model.px(18.0) + a15 - d15) / 2;
            surf.draw_text(
                text,
                tx,
                base1 - band_y,
                clip_x,
                &label,
                15.0,
                fscale,
                FontRole::UiRegular,
                (255, 255, 255),
            );
            let base2 = r.y + model.px(22.0) + (r.h - model.px(22.0) + a12 - d12) / 2;
            surf.draw_text(
                text,
                tx,
                base2 - band_y,
                clip_x,
                "Signed in",
                12.0,
                fscale,
                FontRole::UiRegular,
                (255, 255, 255),
            );
        } else {
            let base = r.y + (r.h + a15 - d15) / 2;
            surf.draw_text(
                text,
                tx,
                base - band_y,
                clip_x,
                &label,
                15.0,
                fscale,
                FontRole::UiRegular,
                (255, 255, 255),
            );
        }
    }
}

fn paint_popup_frame(surf: &mut ShmSurface, r: RectI, scale: f32, band_y: i32) {
    let ly = r.y - band_y;
    let bdr = scale.round().max(1.0) as i32;
    surf.blend_rect(r.x, ly, r.w, r.h, (43, 43, 43), 242);
    surf.stroke_rect(r.x, ly, r.w, r.h, bdr, (118, 118, 118));
}

fn paint_power_menu_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
) {
    let Some(&mr) = model.rects.get("menu") else {
        return;
    };
    if mr.bottom() < band_y || mr.y > band_y + surf.height() as i32 {
        return;
    }
    paint_popup_frame(surf, mr, model.scale, band_y);
    let fscale = model.font_scale();
    let (a, d, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    for act in &model.power_items {
        let key = format!("menu:{}", act.label());
        let Some(&ir) = model.rects.get(&key) else {
            continue;
        };
        if model.hover.as_deref() == Some(key.as_str()) {
            surf.blend_rect(ir.x, ir.y - band_y, ir.w, ir.h, (255, 255, 255), 40);
        }
        let base = ir.y + (ir.h + a - d) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(16.0),
            base - band_y,
            ir.right() - model.px(8.0),
            act.label(),
            15.0,
            fscale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
    }
}

fn paint_layout_menu_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
) {
    let Some(&mr) = model.rects.get("lmenu") else {
        return;
    };
    if mr.bottom() < band_y || mr.y > band_y + surf.height() as i32 {
        return;
    }
    paint_popup_frame(surf, mr, model.scale, band_y);
    let fscale = model.font_scale();
    let (ab, db, _) = text.line_metrics(15.0, fscale, FontRole::UiBold);
    let (ar, dr, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    for (i, (short, long_name)) in model.layout_items.iter().enumerate() {
        let key = format!("lmenu:{i}");
        let Some(&ir) = model.rects.get(&key) else {
            continue;
        };
        if i == model.layout_index {
            surf.blend_rect(ir.x, ir.y - band_y, ir.w, ir.h, (255, 255, 255), 30);
            surf.fill_rect(
                ir.x,
                ir.y + model.px(8.0) - band_y,
                model.px(3.0).max(2),
                ir.h - model.px(16.0),
                (0, 120, 215),
            );
        }
        if model.hover.as_deref() == Some(key.as_str()) {
            surf.blend_rect(ir.x, ir.y - band_y, ir.w, ir.h, (255, 255, 255), 40);
        }
        let base_b = ir.y + (ir.h + ab - db) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(16.0),
            base_b - band_y,
            ir.x + model.px(70.0),
            short,
            15.0,
            fscale,
            FontRole::UiBold,
            (255, 255, 255),
        );
        let base_r = ir.y + (ir.h + ar - dr) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(76.0),
            base_r - band_y,
            ir.right() - model.px(8.0),
            long_name,
            15.0,
            fscale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
    }
}

fn paint_session_menu_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
) {
    let Some(&mr) = model.rects.get("smenu") else {
        return;
    };
    if mr.bottom() < band_y || mr.y > band_y + surf.height() as i32 {
        return;
    }
    paint_popup_frame(surf, mr, model.scale, band_y);
    let fscale = model.font_scale();
    let (a, d, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    for (i, sess) in model.sessions.iter().enumerate() {
        let key = format!("smenu:{i}");
        let Some(&ir) = model.rects.get(&key) else {
            continue;
        };
        if i == model.session_index {
            surf.blend_rect(ir.x, ir.y - band_y, ir.w, ir.h, (255, 255, 255), 30);
            surf.fill_rect(
                ir.x,
                ir.y + model.px(8.0) - band_y,
                model.px(3.0).max(2),
                ir.h - model.px(16.0),
                (0, 120, 215),
            );
        }
        if model.hover.as_deref() == Some(key.as_str()) {
            surf.blend_rect(ir.x, ir.y - band_y, ir.w, ir.h, (255, 255, 255), 40);
        }
        let base = ir.y + (ir.h + a - d) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(16.0),
            base - band_y,
            ir.right() - model.px(8.0),
            &sess.name,
            15.0,
            fscale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
    }
}

fn paint_a11y_menu_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
) {
    let Some(&mr) = model.rects.get("amenu") else {
        return;
    };
    if mr.bottom() < band_y || mr.y > band_y + surf.height() as i32 {
        return;
    }
    paint_popup_frame(surf, mr, model.scale, band_y);
    let fscale = model.font_scale();
    let (a, d, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let rows = [
        ("amenu:high_contrast", "High contrast", model.high_contrast),
        ("amenu:large_text", "Large text", model.large_text),
        ("amenu:smooth_text", "Smooth text", model.cfg.smooth_text),
    ];
    for (key, label, active) in rows {
        let Some(&ir) = model.rects.get(key) else {
            continue;
        };
        if active {
            surf.blend_rect(ir.x, ir.y - band_y, ir.w, ir.h, (255, 255, 255), 24);
            surf.fill_rect(
                ir.x,
                ir.y + model.px(8.0) - band_y,
                model.px(3.0).max(2),
                ir.h - model.px(16.0),
                (0, 120, 215),
            );
        }
        if model.hover.as_deref() == Some(key) {
            surf.blend_rect(ir.x, ir.y - band_y, ir.w, ir.h, (255, 255, 255), 40);
        }
        let base = ir.y + (ir.h + a - d) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(16.0),
            base - band_y,
            ir.right() - model.px(52.0),
            label,
            15.0,
            fscale,
            FontRole::UiRegular,
            (255, 255, 255),
        );
        let state_str = if active { "On" } else { "Off" };
        let sw = text.measure_width(state_str, 13.0, fscale, FontRole::UiRegular);
        surf.draw_text(
            text,
            ir.right() - sw - model.px(14.0),
            base - band_y,
            ir.right() - model.px(8.0),
            state_str,
            13.0,
            fscale,
            FontRole::UiRegular,
            if active { (126, 206, 255) } else { (170, 178, 190) },
        );
    }
}

// ---------------------------------------------------------------------------
// Text helpers (soft drop shadow, left-elide, word-wrap, clock/date formatting)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_shadow_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    baseline_y: i32,
    clip_max_x: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
    ui_scale: f32,
) -> i32 {
    let (asc, desc, _) = text.line_metrics(logical_px, scale, role);
    let bh = surf.height() as i32;
    let pad_y = (ui_scale * 2.0).ceil() as i32 + 4;
    // Fast band-cull: skip all shadow + glyph rasterization when text lies completely outside this band!
    if baseline_y + desc + pad_y <= 0 || baseline_y - asc - pad_y >= bh {
        return text.measure_width(s, logical_px, scale, role);
    }

    let tw = text.measure_width(s, logical_px, scale, role);
    let bw = surf.width() as i32;
    let sx0 = (x - 4).clamp(0, bw);
    let sy0 = (baseline_y - asc - 4).clamp(0, bh);
    let sx1 = (x + tw + pad_y).clamp(0, bw);
    let sy1 = (baseline_y + desc + pad_y).clamp(0, bh);

    if sx0 < sx1 && sy0 < sy1 {
        let rw = (sx1 - sx0) as usize;
        let rh = (sy1 - sy0) as usize;
        let stride = (bw as usize) * 4;
        let mut saved = vec![0u8; rw * rh * 4];
        {
            let src = surf.pixels();
            for row in 0..rh {
                let soff = ((sy0 as usize + row) * stride) + (sx0 as usize) * 4;
                saved[row * rw * 4..(row + 1) * rw * 4]
                    .copy_from_slice(&src[soff..soff + rw * 4]);
            }
        }
        let d1 = (0.5 * ui_scale).round().max(1.0) as i32;
        let d2 = (1.0 * ui_scale).round().max(1.0) as i32;
        surf.draw_text(text, x, baseline_y + d1, clip_max_x, s, logical_px, scale, role, (0, 0, 0));
        surf.draw_text(text, x + d1, baseline_y + d1, clip_max_x, s, logical_px, scale, role, (0, 0, 0));
        surf.draw_text(text, x, baseline_y + d2, clip_max_x, s, logical_px, scale, role, (0, 0, 0));
        {
            let dst = surf.pixels_mut();
            // Blend 70/255 of the black shadow onto the saved pixels
            const SA: u32 = 72;
            const INV: u32 = 255 - SA;
            for row in 0..rh {
                let doff = ((sy0 as usize + row) * stride) + (sx0 as usize) * 4;
                let srow = &saved[row * rw * 4..(row + 1) * rw * 4];
                let drow = &mut dst[doff..doff + rw * 4];
                for i in 0..(rw * 4) {
                    if (i & 3) == 3 {
                        drow[i] = 255;
                    } else {
                        drow[i] = ((drow[i] as u32 * SA + srow[i] as u32 * INV + 127) / 255) as u8;
                    }
                }
            }
        }
    }

    surf.draw_text(text, x, baseline_y, clip_max_x, s, logical_px, scale, role, color)
}

fn elide_left(text: &mut TextEngine, s: &str, logical_px: f32, scale: f32, max_w: i32) -> String {
    if text.measure_width(s, logical_px, scale, FontRole::UiRegular) <= max_w {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    for start in 1..chars.len() {
        let sub: String = format!("…{}", chars[start..].iter().collect::<String>());
        if text.measure_width(&sub, logical_px, scale, FontRole::UiRegular) <= max_w {
            return sub;
        }
    }
    chars.last().map(|c| c.to_string()).unwrap_or_default()
}

pub fn wrap_text(
    text: &mut TextEngine,
    s: &str,
    logical_px: f32,
    scale: f32,
    max_w: i32,
) -> Vec<String> {
    let mut lines = Vec::new();
    for para in s.split('\n') {
        let words: Vec<&str> = para.split_whitespace().collect();
        if words.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = words[0].to_string();
        for w in &words[1..] {
            let cand = format!("{cur} {w}");
            if text.measure_width(&cand, logical_px, scale, FontRole::UiRegular) <= max_w {
                cur = cand;
            } else {
                lines.push(cur);
                cur = (*w).to_string();
            }
        }
        lines.push(cur);
    }
    lines
}

/// Format current (or fixed) clock and date matching `lockui.py::paint_lock_text` 1:1.
pub fn format_clock_date(
    clock_24h: bool,
    fixed: Option<(u32, u32, u32, u32, u32)>,
) -> (String, Option<&'static str>, String) {
    let (hour, min, wday, mon, mday) = if let Some(t) = fixed {
        t
    } else {
        let mut now: libc::time_t = 0;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe {
            libc::time(&mut now);
            libc::localtime_r(&now, &mut tm);
        }
        (
            tm.tm_hour.clamp(0, 23) as u32,
            tm.tm_min.clamp(0, 59) as u32,
            tm.tm_wday.clamp(0, 6) as u32,
            (tm.tm_mon + 1).clamp(1, 12) as u32,
            tm.tm_mday.clamp(1, 31) as u32,
        )
    };

    const DAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];

    let (time_str, ampm) = if clock_24h {
        (format!("{hour:02}:{min:02}"), None)
    } else {
        let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
        let ap = if hour >= 12 { "PM" } else { "AM" };
        (format!("{h12}:{min:02}"), Some(ap))
    };

    let day_name = DAYS[(wday as usize).min(6)];
    let mon_name = MONTHS[(mon.saturating_sub(1) as usize).min(11)];
    let date_str = format!("{day_name}, {mon_name} {mday}");
    (time_str, ampm, date_str)
}

/// Parse `"YYYY-MM-DD HH:MM"` into `(hour, min, wday_0sun, month_1, mday)` using Zeller/Sakamoto.
pub fn parse_fixed_time(raw: &str) -> Option<(u32, u32, u32, u32, u32)> {
    let (dpart, tpart) = raw.trim().split_once(' ')?;
    let mut dp = dpart.split('-');
    let y: i32 = dp.next()?.parse().ok()?;
    let m: u32 = dp.next()?.parse().ok()?;
    let d: u32 = dp.next()?.parse().ok()?;
    let mut tp = tpart.split(':');
    let hh: u32 = tp.next()?.parse().ok()?;
    let mm: u32 = tp.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 {
        return None;
    }
    // Sakamoto's day-of-week algorithm (0 = Sunday)
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y_adj = if m < 3 { y - 1 } else { y };
    let wday = ((y_adj + y_adj / 4 - y_adj / 100 + y_adj / 400 + T[(m - 1) as usize] + d as i32)
        .rem_euclid(7)) as u32;
    Some((hh, mm, wday, m, d))
}
