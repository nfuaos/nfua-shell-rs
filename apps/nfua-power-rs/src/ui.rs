//! Control Panel > Hardware and Sound > Power Options native X11 MIT-SHM UI.
//!
//! 1:1 visual & behavioral parity with `nfua-power/ui.py`:
//! - Four pages: `plans` ("Power Options"), `edit` ("Edit Plan Settings"),
//!   `buttons` ("System Settings"), and `advanced` ("Advanced Settings").
//! - Desktop & Laptop layouts (On battery / Plugged in columns, lid action, Battery saver,
//!   60 Hz auto-profile checkbox).
//! - Full toolkit integration: `window_geom`, `xcursor::CursorManager`, `wheel::WheelCoalescer`,
//!   `clipboard::ClipboardManager`, `context_menu::show_menubar_menu_with_expose`,
//!   `dialogs::show_about_dialog` / `show_shortcuts_dialog` (strict 90° sharp NFUA 3×3 logo).
//! - Zero-flicker MIT-SHM presentation with `BackPixmap::NONE` and `conn.sync()`.

use crate::cooling::{self, CoolingState};
use crate::icons::{self, GlyphKind};
use crate::power::{
    self, action_text, plan_text, PlansInfo, UpowerState, ACTIONS, LID_ACTIONS, PLANS,
    SAVER_LEVELS, UI_APP,
};
use crate::theme::{Palette, Rgb};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuMark, MenuOutcome,
};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::paths;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self as shell_theme, ThemeCache};
use nfua_common_rs::xkb;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, EventMask, KeyButMask, Mapping};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Plans,
    Edit,
    Buttons,
    Advanced,
}

impl Page {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "plans" => Some(Self::Plans),
            "edit" => Some(Self::Edit),
            "buttons" => Some(Self::Buttons),
            "advanced" => Some(Self::Advanced),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plans => "plans",
            Self::Edit => "edit",
            Self::Buttons => "buttons",
            Self::Advanced => "advanced",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Plans => "Power Options",
            Self::Edit => "Edit Plan Settings",
            Self::Buttons => "System Settings",
            Self::Advanced => "Advanced Settings",
        }
    }
}

pub struct UiOpts {
    pub page: Page,
    pub standalone: bool,
    pub shot: Option<PathBuf>,
    pub theme_override: Option<bool>,
    pub show_extra: bool,
    pub laptop_demo: bool,
}

impl Default for UiOpts {
    fn default() -> Self {
        Self {
            page: Page::Plans,
            standalone: false,
            shot: None,
            theme_override: None,
            show_extra: false,
            laptop_demo: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HitId {
    Back,
    Forward,
    Recent,
    Up,
    Refresh,
    Search,
    Crumb(usize),
    Menu(usize),
    SideHome,
    SideButtons,
    SideLid,
    SideDisplay,
    SideSleep,
    SideSound,
    PlanRadio(String),
    PlanEdit(String),
    FanBoostCheck,
    VendorFanCombo,
    EditDisplayCombo,
    EditSleepCombo,
    EditDisplayBatteryCombo,
    EditSleepBatteryCombo,
    EditMethodCombo,
    EditSaverCombo,
    EditAutoProfileCheck,
    EditRestoreDefaults,
    EditOpenAdvanced,
    BtnPowerCombo,
    BtnSleepCombo,
    BtnPowerBatteryCombo,
    BtnSleepBatteryCombo,
    BtnLidCombo,
    BtnLidBatteryCombo,
    PwRadio(bool),
    SaveBtn,
    CancelBtn,
    AdvPlanCombo,
    AdvToggleGroup(String),
    AdvPickSetting(String),
    AdvRestoreDefaults,
    AdvApplyBtn,
    AdvOkBtn,
    AdvCancelBtn,
}

#[derive(Debug, Clone)]
struct HitZone {
    rect: Rect,
    id: HitId,
    cursor: CursorKind,
    enabled: bool,
}

#[derive(Debug, Clone)]
struct EditDraft {
    plan: String,
    display_off: i64,
    sleep_after: i64,
    display_off_battery: i64,
    sleep_after_battery: i64,
    display_method: String,
    saver_threshold: i64,
    ac_battery_auto_profile: bool,
    hdd_spindown: i64,
    lock_on_idle: bool,
}

#[derive(Debug, Clone)]
struct ButtonsDraft {
    button: String,
    sleep_button: String,
    button_battery: String,
    sleep_button_battery: String,
    lid: String,
    lid_battery: String,
    wakeup_password: bool,
}

struct AppState {
    page: Page,
    history: Vec<Page>,
    pos: usize,
    laptop_demo: bool,
    laptop: bool,
    has_method: bool,
    can_sleep: bool,
    plans: PlansInfo,
    settings: Map<String, Value>,
    outside: Map<String, Value>,
    upower: UpowerState,
    cooling: CoolingState,
    editing_plan: Option<String>,
    edit_draft: EditDraft,
    buttons_draft: ButtonsDraft,
    adv_expanded: HashSet<String>,
    adv_selected: Option<String>,
    adv_plan: String,
    search_text: String,
    search_focused: bool,
    result_error: Option<String>,
    /// Opened from an automation session (CLAUDE* / NFUA_AUTOMATION): show everything, change nothing.
    read_only: bool,
    scroll_y: i32,
    content_h: i32,
    viewport_h: i32,
    body_sb: Option<VScrollbar>,
    sb_drag: Option<i32>,
    sb_hover: bool,
    hover: Option<HitId>,
    hits: Vec<HitZone>,
    menubar_rects: Vec<Rect>,
    crumb_targets: Vec<(String, CrumbTarget)>,
    started_cmds: Vec<Vec<String>>,
    theme_pin: String,
    theme_override: Option<bool>,
    pal: Palette,
}

#[derive(Debug, Clone)]
enum CrumbTarget {
    Page(Page),
    Cmd(Vec<String>),
}

impl AppState {
    fn new(opts: &UiOpts) -> Self {
        let mut st = Self::offline(opts);
        st.refresh();
        st
    }

    /// State with built-in defaults, before the first `refresh()` (no tools, no buses).
    fn offline(opts: &UiOpts) -> Self {
        // All four power plans are always shown directly under Preferred plans; keep `--show-extra` accepted for compatibility.
        let _ = opts.show_extra;
        Self {
            page: opts.page,
            history: vec![opts.page],
            pos: 0,
            laptop_demo: opts.laptop_demo,
            laptop: false,
            has_method: false,
            can_sleep: true,
            plans: PlansInfo::default(),
            settings: Map::new(),
            outside: Map::new(),
            upower: UpowerState::default(),
            cooling: cooling::inspect(None, false),
            editing_plan: None,
            edit_draft: EditDraft {
                plan: "balanced".into(),
                display_off: 10,
                sleep_after: 30,
                display_off_battery: 5,
                sleep_after_battery: 15,
                display_method: "dpms".into(),
                saver_threshold: 20,
                ac_battery_auto_profile: false,
                hdd_spindown: 20,
                lock_on_idle: true,
            },
            buttons_draft: ButtonsDraft {
                button: "ask".into(),
                sleep_button: "nothing".into(),
                button_battery: "ask".into(),
                sleep_button_battery: "nothing".into(),
                lid: "sleep".into(),
                lid_battery: "sleep".into(),
                wakeup_password: true,
            },
            adv_expanded: ["hard_disk", "display", "sleep", "buttons", "cooling", "battery"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            adv_selected: None,
            adv_plan: "balanced".into(),
            search_text: String::new(),
            search_focused: false,
            result_error: None,
            read_only: cooling::in_automation(),
            scroll_y: 0,
            content_h: 0,
            viewport_h: 0,
            body_sb: None,
            sb_drag: None,
            sb_hover: false,
            hover: None,
            hits: Vec::new(),
            menubar_rects: Vec::new(),
            crumb_targets: Vec::new(),
            started_cmds: Vec::new(),
            theme_pin: "follow".into(),
            theme_override: opts.theme_override,
            pal: Palette::resolve("follow", opts.theme_override),
        }
    }

    fn refresh(&mut self) {
        // One `powerprofilesctl list` per refresh, shared by every reader below.
        self.plans = power::plans();
        let active = power::active_plan_from(Some(&self.plans));
        self.settings = power::settings(Some(&active), None);
        self.outside = power::outside_state_with(&self.plans);
        self.upower = power::upower(None);
        if self.laptop_demo {
            self.upower.reachable = true;
            self.upower.lid_present = true;
            self.upower.battery.present = true;
            self.upower.battery.percent = Some(78.0);
            self.upower.battery.state = Some("discharging".into());
        }
        self.laptop = self.upower.is_laptop();
        self.cooling = power::cooling_state(Some(!cooling::in_automation()));
        self.has_method = power::override_prog("display_off").is_some();
        self.can_sleep = power::possible("sleep");
        self.theme_pin = self
            .settings
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("follow")
            .to_string();
        self.pal = Palette::resolve(&self.theme_pin, self.theme_override);
        self.result_error = None;
        self.reload_drafts();
        self.rebuild_crumbs();
    }

    fn reload_drafts(&mut self) {
        let active = self
            .plans
            .active
            .clone()
            .unwrap_or_else(|| "balanced".into());
        let plan = self
            .editing_plan
            .clone()
            .unwrap_or_else(|| active.clone());
        let pt = power::timeouts_for_plan(Some(&plan), None);
        let pdef = power::plan_defaults(&plan);
        let hdd_spindown = if plan == active {
            self.settings
                .get("hdd_spindown")
                .and_then(Value::as_i64)
                .unwrap_or(pdef.hdd_spindown)
        } else {
            pdef.hdd_spindown
        };
        let lock_on_idle = if plan == active {
            self.settings
                .get("lock_on_idle")
                .and_then(Value::as_bool)
                .unwrap_or(pdef.lock_on_idle)
        } else {
            pdef.lock_on_idle
        };
        self.edit_draft = EditDraft {
            plan: plan.clone(),
            display_off: pt.get("display_off").and_then(Value::as_i64).unwrap_or(pdef.display_off),
            sleep_after: pt.get("sleep_after").and_then(Value::as_i64).unwrap_or(pdef.sleep_after),
            display_off_battery: pt
                .get("display_off_battery")
                .and_then(Value::as_i64)
                .unwrap_or(pdef.display_off_battery),
            sleep_after_battery: pt
                .get("sleep_after_battery")
                .and_then(Value::as_i64)
                .unwrap_or(pdef.sleep_after_battery),
            display_method: self
                .settings
                .get("display_method")
                .and_then(Value::as_str)
                .unwrap_or("dpms")
                .to_string(),
            saver_threshold: self
                .settings
                .get("saver_threshold")
                .and_then(Value::as_i64)
                .unwrap_or(20),
            ac_battery_auto_profile: self
                .settings
                .get("ac_battery_auto_profile")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            hdd_spindown,
            lock_on_idle,
        };
        self.adv_plan = plan;
        self.buttons_draft = ButtonsDraft {
            button: self
                .settings
                .get("button")
                .and_then(Value::as_str)
                .unwrap_or("ask")
                .to_string(),
            sleep_button: self
                .settings
                .get("sleep_button")
                .and_then(Value::as_str)
                .unwrap_or("nothing")
                .to_string(),
            button_battery: self
                .settings
                .get("button_battery")
                .and_then(Value::as_str)
                .unwrap_or("ask")
                .to_string(),
            sleep_button_battery: self
                .settings
                .get("sleep_button_battery")
                .and_then(Value::as_str)
                .unwrap_or("nothing")
                .to_string(),
            lid: self
                .settings
                .get("lid")
                .and_then(Value::as_str)
                .unwrap_or("sleep")
                .to_string(),
            lid_battery: self
                .settings
                .get("lid_battery")
                .and_then(Value::as_str)
                .unwrap_or("sleep")
                .to_string(),
            wakeup_password: self
                .settings
                .get("wakeup_password")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        };
    }

    fn rebuild_crumbs(&mut self) {
        let mut c = vec![
            (
                "Control Panel".into(),
                CrumbTarget::Cmd(vec!["nfua-settings".into(), "--control".into(), "home".into()]),
            ),
            (
                "Hardware and Sound".into(),
                CrumbTarget::Cmd(vec![
                    "nfua-settings".into(),
                    "--control".into(),
                    "hardware".into(),
                ]),
            ),
            ("Power Options".into(), CrumbTarget::Page(Page::Plans)),
        ];
        if self.page != Page::Plans {
            c.push((self.page.title().into(), CrumbTarget::Page(self.page)));
        }
        self.crumb_targets = c;
    }

    fn navigate(&mut self, page: Page, remember: bool) {
        if page == Page::Plans {
            self.editing_plan = None;
        }
        if remember {
            self.history.truncate(self.pos + 1);
            self.history.push(page);
            self.pos = self.history.len() - 1;
        }
        self.page = page;
        self.scroll_y = 0;
        self.sb_drag = None;
        self.sb_hover = false;
        self.refresh();
    }

    fn go_back(&mut self) {
        if self.pos > 0 {
            self.pos -= 1;
            let target = self.history[self.pos];
            self.navigate(target, false);
        }
    }

    fn go_forward(&mut self) {
        if self.pos + 1 < self.history.len() {
            self.pos += 1;
            let target = self.history[self.pos];
            self.navigate(target, false);
        }
    }

    fn go_up(&mut self) {
        if self.page == Page::Plans {
            self.launch_cmd(&["nfua-settings", "--control", "hardware"]);
        } else {
            self.navigate(Page::Plans, true);
        }
    }

    fn launch_cmd(&mut self, argv: &[&str]) {
        let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        self.started_cmds.push(owned.clone());
        if owned.is_empty() {
            return;
        }
        if let Some(exe) = power::which(&owned[0]) {
            let mut cmd = Command::new(exe);
            cmd.args(&owned[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = paths::spawn_reaped(&mut cmd);
        }
    }

    /// True (and the reason shown) when this window must not change anything.
    fn refuse_write(&mut self) -> bool {
        if self.read_only {
            self.result_error = Some(READ_ONLY_TEXT.into());
        }
        self.read_only
    }

    fn choose_plan(&mut self, name: &str) {
        if self.plans.active.as_deref() == Some(name) {
            return;
        }
        if self.refuse_write() {
            return;
        }
        let (ok, text) = power::set_plan(name);
        self.refresh();
        if !ok {
            self.result_error = Some(text);
        }
    }

    fn set_theme(&mut self, key: &str) {
        if !self.read_only {
            let mut vals = Map::new();
            vals.insert("theme".into(), json!(key));
            let _ = power::send_settings(&vals);
        }
        // Read-only sessions still switch the look of this window, they just do not save it.
        self.theme_override = None;
        self.theme_pin = key.to_string();
        self.pal = Palette::resolve(&self.theme_pin, None);
    }

    fn restore_edit_defaults(&mut self) {
        let pdef = power::plan_defaults(&self.edit_draft.plan);
        self.edit_draft.display_off = pdef.display_off;
        self.edit_draft.sleep_after = pdef.sleep_after;
        self.edit_draft.display_off_battery = pdef.display_off_battery;
        self.edit_draft.sleep_after_battery = pdef.sleep_after_battery;
        self.edit_draft.hdd_spindown = pdef.hdd_spindown;
        self.edit_draft.lock_on_idle = pdef.lock_on_idle;
        self.edit_draft.display_method = "dpms".into();
        self.edit_draft.saver_threshold = 20;
        self.edit_draft.ac_battery_auto_profile = false;
    }

    /// Per-plan timeouts and the other Edit Plan Settings values, taken from the drafts.
    fn edit_payload(&self) -> (Map<String, Value>, Map<String, Value>) {
        let mut timeouts = Map::new();
        timeouts.insert("display_off".into(), json!(self.edit_draft.display_off));
        if self.can_sleep {
            timeouts.insert("sleep_after".into(), json!(self.edit_draft.sleep_after));
        }
        let mut other = Map::new();
        if self.has_method {
            other.insert("display_method".into(), json!(self.edit_draft.display_method));
        }
        if self.laptop {
            timeouts.insert(
                "display_off_battery".into(),
                json!(self.edit_draft.display_off_battery),
            );
            if self.can_sleep {
                timeouts.insert(
                    "sleep_after_battery".into(),
                    json!(self.edit_draft.sleep_after_battery),
                );
            }
            if self.plans.offered.iter().any(|p| p == "power-saver") {
                other.insert(
                    "saver_threshold".into(),
                    json!(self.edit_draft.saver_threshold),
                );
            }
            other.insert(
                "ac_battery_auto_profile".into(),
                json!(self.edit_draft.ac_battery_auto_profile),
            );
        }
        (timeouts, other)
    }

    /// Write a payload; `Err` carries the "Not saved" text.
    fn write_payload(
        plan: &str,
        timeouts: &Map<String, Value>,
        settings: &[&Map<String, Value>],
    ) -> Result<(), String> {
        let (ok, text) = power::send_plan_timeouts(plan, timeouts);
        if !ok {
            return Err(format!("Not saved: {text}"));
        }
        for vals in settings.iter().filter(|m| !m.is_empty()) {
            let (ok, text) = power::send_settings(vals);
            if !ok {
                return Err(format!("Not saved: {text}"));
            }
        }
        Ok(())
    }

    fn save_edit(&mut self, go_back_to_plans: bool) {
        if self.refuse_write() {
            return;
        }
        let (timeouts, other) = self.edit_payload();
        if let Err(e) = Self::write_payload(&self.edit_draft.plan, &timeouts, &[&other]) {
            self.result_error = Some(e);
            return;
        }
        if go_back_to_plans {
            self.navigate(Page::Plans, true);
        } else {
            self.refresh();
        }
    }

    fn save_buttons(&mut self) {
        if self.refuse_write() {
            return;
        }
        let mut vals = Map::new();
        vals.insert("button".into(), json!(self.buttons_draft.button));
        vals.insert("sleep_button".into(), json!(self.buttons_draft.sleep_button));
        vals.insert(
            "wakeup_password".into(),
            json!(self.buttons_draft.wakeup_password),
        );
        if self.laptop {
            vals.insert(
                "button_battery".into(),
                json!(self.buttons_draft.button_battery),
            );
            vals.insert(
                "sleep_button_battery".into(),
                json!(self.buttons_draft.sleep_button_battery),
            );
            vals.insert("lid".into(), json!(self.buttons_draft.lid));
            vals.insert("lid_battery".into(), json!(self.buttons_draft.lid_battery));
        }
        let (ok, text) = power::send_settings(&vals);
        if ok {
            self.navigate(Page::Plans, true);
        } else {
            self.result_error = Some(format!("Not saved: {text}"));
        }
    }

    /// Everything Advanced settings' OK / Apply writes, from ONE snapshot of the drafts.
    /// (It used to save the timeouts first, which refreshed and reloaded every draft from disk,
    /// so the hard disk, idle lock, button, wakeup password and lid edits were thrown away.)
    fn advanced_payload(&self) -> (Map<String, Value>, Map<String, Value>, Map<String, Value>) {
        let (timeouts, other) = self.edit_payload();
        let globals = advanced_global_values(
            &self.buttons_draft,
            &self.edit_draft,
            self.adv_plan_is_active(),
            self.laptop,
        );
        (timeouts, other, globals)
    }

    fn save_advanced(&mut self, close_after: bool) {
        if self.refuse_write() {
            return;
        }
        let (timeouts, other, globals) = self.advanced_payload();
        if let Err(e) = Self::write_payload(&self.edit_draft.plan, &timeouts, &[&other, &globals]) {
            self.result_error = Some(e);
            return;
        }
        if close_after {
            self.navigate(Page::Plans, true);
        } else {
            self.refresh();
        }
    }

    fn adv_plan_is_active(&self) -> bool {
        plan_is_active(self.plans.active.as_deref(), &self.edit_draft.plan)
    }

    fn address_string(&self) -> String {
        self.crumb_targets
            .iter()
            .map(|(t, _)| t.as_str())
            .collect::<Vec<_>>()
            .join("\\")
    }

    fn state_json(&self) -> Value {
        let crumbs: Vec<&str> = self.crumb_targets.iter().map(|(t, _)| t.as_str()).collect();
        let hist: Vec<&str> = self.history.iter().map(|p| p.as_str()).collect();
        let mut st = Map::new();
        st.insert("page".into(), json!(self.page.as_str()));
        st.insert("title".into(), json!(self.page.title()));
        st.insert("crumbs".into(), json!(crumbs));
        st.insert("history".into(), json!(hist));
        st.insert("pos".into(), json!(self.pos));
        st.insert("started".into(), json!(self.started_cmds));
        st.insert("theme".into(), json!(if self.pal.light { "light" } else { "dark" }));
        st.insert("laptop".into(), json!(self.laptop));
        st.insert("read_only".into(), json!(self.read_only));

        match self.page {
            Page::Plans => {
                let mut pm = Map::new();
                for &n in PLANS {
                    pm.insert(
                        n.into(),
                        json!({
                            "checked": self.plans.active.as_deref() == Some(n),
                            "enabled": true,
                        }),
                    );
                }
                st.insert("plans".into(), Value::Object(pm));
                st.insert("cooling".into(), self.cooling.to_json());
                st.insert("fan_boost_shown".into(), json!(self.cooling.fan_boost_available));
                st.insert("vendor_fan_shown".into(), json!(self.cooling.vendor_fan.available));
            }
            Page::Edit | Page::Advanced => {
                st.insert("editing_plan".into(), json!(self.edit_draft.plan));
                st.insert("display".into(), json!(self.edit_draft.display_off));
                st.insert("sleep".into(), json!(self.edit_draft.sleep_after));
                st.insert(
                    "method".into(),
                    if self.has_method {
                        json!(self.edit_draft.display_method)
                    } else {
                        Value::Null
                    },
                );
                st.insert("sleep_enabled".into(), json!(self.can_sleep));
                if self.laptop {
                    st.insert(
                        "display_battery".into(),
                        json!(self.edit_draft.display_off_battery),
                    );
                    st.insert(
                        "sleep_battery".into(),
                        json!(self.edit_draft.sleep_after_battery),
                    );
                    st.insert("saver".into(), json!(self.edit_draft.saver_threshold));
                    st.insert(
                        "ac_battery_auto_profile".into(),
                        json!(self.edit_draft.ac_battery_auto_profile),
                    );
                }
            }
            Page::Buttons => {
                let choices: Vec<&str> = ACTIONS
                    .iter()
                    .copied()
                    .filter(|a| power::possible(a))
                    .collect();
                st.insert("power".into(), json!(self.buttons_draft.button));
                st.insert("sleepkey".into(), json!(self.buttons_draft.sleep_button));
                st.insert("choices".into(), json!(choices));
                st.insert("wakeup_password".into(), json!(self.buttons_draft.wakeup_password));
                if self.laptop {
                    let lid_choices: Vec<&str> = LID_ACTIONS
                        .iter()
                        .copied()
                        .filter(|a| power::possible(a))
                        .collect();
                    st.insert("power_battery".into(), json!(self.buttons_draft.button_battery));
                    st.insert(
                        "sleepkey_battery".into(),
                        json!(self.buttons_draft.sleep_button_battery),
                    );
                    st.insert("lid".into(), json!(self.buttons_draft.lid));
                    st.insert("lid_battery".into(), json!(self.buttons_draft.lid_battery));
                    st.insert("lid_choices".into(), json!(lid_choices));
                }
            }
        }
        Value::Object(st)
    }
}

// ------------------------------------------------------------------ Text wrapping helper

fn wrap_lines(
    text_eng: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    if s.is_empty() || max_w <= 20 {
        return vec![s.to_string()];
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if text_eng.measure_width(&cand, logical_px, scale, role) <= max_w || cur.is_empty() {
            cur = cand;
        } else {
            lines.push(cur);
            cur = word.to_string();
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn draw_wrapped(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
    underline: bool,
    clip_top: i32,
    clip_bot: i32,
) -> (i32, i32) {
    let lines = wrap_lines(text_eng, s, max_w, logical_px, scale, role);
    let (asc, _desc, lh) = text_eng.line_metrics(logical_px, scale, role);
    let step = lh + (2.0 * scale).round() as i32;
    let bw = surf.width();
    let bh = surf.height();
    let mut max_line_w = 0i32;
    let mut cy = y;
    for line in &lines {
        let lw = text_eng.measure_width(line, logical_px, scale, role);
        max_line_w = max_line_w.max(lw);
        if cy + step >= clip_top && cy <= clip_bot {
            text_eng.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                x,
                cy + asc,
                x + max_w,
                line,
                logical_px,
                scale,
                role,
                color,
            );
            if underline {
                let uy = cy + asc + (2.0 * scale).round().max(1.0) as i32;
                let ut = scale.round().max(1.0) as i32;
                surf.fill_rect(x, uy, lw, ut, color);
            }
        }
        cy += step;
    }
    (max_line_w, (lines.len() as i32) * step)
}

// ------------------------------------------------------------------ Renderer

fn px(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

fn render_app(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icon_loader: &mut IconLoader,
    scale: f32,
) {
    st.hits.clear();
    st.menubar_rects.clear();
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let bar_h = px(38.0, scale);
    let menu_h = px(24.0, scale);
    let body_top = bar_h + menu_h;
    st.viewport_h = (h - body_top).max(1);

    // Clear full background
    surf.clear(pal.cp_bg);

    // ---- Body (drawn first so scroll overflow is cleanly clipped under toolbar/menubar)
    let side_w = if st.page == Page::Plans {
        px(236.0, scale)
    } else {
        0
    };
    let page_x = side_w;
    let page_w = (w - side_w).max(100);

    // Render scrollable page content
    render_page(
        st,
        surf,
        text,
        scale,
        page_x,
        body_top,
        page_w,
        h,
    );

    // Sidebar on Plans page
    if st.page == Page::Plans {
        render_sidebar(st, surf, text, scale, body_top, side_w, h);
    }

    // ---- Top toolbar (`cpbar`: 38px logical)
    surf.fill_rect(0, 0, w, bar_h, pal.cp_bar);
    render_toolbar(st, surf, text, icon_loader, scale, w, bar_h, t1);

    // ---- Menubar (24px logical)
    surf.fill_rect(0, bar_h, w, menu_h, pal.cp_menu);
    surf.fill_rect(0, bar_h + menu_h - t1, w, t1, pal.cp_menu_line);
    render_menubar(st, surf, text, scale, bar_h, menu_h);
}

fn render_toolbar(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icon_loader: &mut IconLoader,
    scale: f32,
    w: i32,
    bar_h: i32,
    t1: i32,
) {
    let pal = st.pal;
    let mut x = px(8.0, scale);
    let btn_y = (bar_h - px(26.0, scale)) / 2;
    let btn_h = px(26.0, scale);

    let nav_btns: &[(HitId, GlyphKind, f32, i32, bool)] = &[
        (HitId::Back, GlyphKind::Back, 13.0, px(26.0, scale), st.pos > 0),
        (
            HitId::Forward,
            GlyphKind::Forward,
            13.0,
            px(26.0, scale),
            st.pos + 1 < st.history.len(),
        ),
        (HitId::Recent, GlyphKind::ChevronDown, 8.0, px(16.0, scale), true),
        (HitId::Up, GlyphKind::Up, 13.0, px(26.0, scale), true),
    ];

    for (id, kind, gsize, bw, enabled) in nav_btns {
        let r = Rect {
            x,
            y: btn_y,
            w: *bw,
            h: btn_h,
        };
        if *enabled && st.hover.as_ref() == Some(id) {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.cp_menu_hover);
        }
        let col = if *enabled {
            pal.cp_glyph
        } else {
            pal.cp_glyph_off
        };
        icons::draw_glyph(
            surf,
            *kind,
            r.x as f32 + r.w as f32 * 0.5,
            r.y as f32 + r.h as f32 * 0.5,
            gsize * scale,
            col,
        );
        st.hits.push(HitZone {
            rect: r,
            id: id.clone(),
            cursor: if *enabled {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            },
            enabled: *enabled,
        });
        x += *bw;
    }

    x += px(6.0, scale);
    let search_w = px(236.0, scale);
    let right_pad = px(10.0, scale);
    let reload_w = px(26.0, scale);
    let gap_search = px(8.0, scale);
    let field_h = px(24.0, scale);
    let field_y = (bar_h - field_h) / 2;

    let search_x = (w - right_pad - search_w).max(x + px(120.0, scale));
    let reload_x = search_x - gap_search - reload_w;
    let addr_w = (reload_x - x).max(px(80.0, scale));

    // Address bar frame
    let addr_r = Rect {
        x,
        y: field_y,
        w: addr_w,
        h: field_h,
    };
    surf.fill_rect(addr_r.x, addr_r.y, addr_r.w, addr_r.h, pal.cp_field);
    surf.stroke_rect(addr_r.x, addr_r.y, addr_r.w, addr_r.h, t1, pal.cp_field_border);

    // Control Panel PNG icon inside address bar
    let mut cx = addr_r.x + px(4.0, scale);
    let ic_sz = px(16.0, scale).max(16) as u32;
    if let Some(ic) = icons::load_control_icon(icon_loader, ic_sz) {
        let iy = addr_r.y + (addr_r.h - ic.h as i32) / 2;
        surf.blit_icon(cx, iy, &ic);
    }
    cx += px(20.0, scale);

    // Breadcrumbs
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let text_base = addr_r.y + (addr_r.h + asc - desc) / 2;
    let crumbs: Vec<String> = st.crumb_targets.iter().map(|(t, _)| t.clone()).collect();
    for (idx, label) in crumbs.iter().enumerate() {
        let chev_w = px(18.0, scale);
        if cx + chev_w >= addr_r.x + addr_r.w - px(4.0, scale) {
            break;
        }
        icons::draw_glyph(
            surf,
            GlyphKind::ChevronRight,
            cx as f32 + chev_w as f32 * 0.5,
            addr_r.y as f32 + addr_r.h as f32 * 0.5,
            8.0 * scale,
            pal.cp_dim,
        );
        cx += chev_w;
        let pad_c = px(4.0, scale);
        let tw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
        let cw = (tw + pad_c * 2).min((addr_r.x + addr_r.w - px(4.0, scale) - cx).max(0));
        if cw <= 0 {
            break;
        }
        let cr = Rect {
            x: cx,
            y: addr_r.y + t1,
            w: cw,
            h: addr_r.h - t1 * 2,
        };
        let cid = HitId::Crumb(idx);
        if st.hover.as_ref() == Some(&cid) {
            surf.fill_rect(cr.x, cr.y, cr.w, cr.h, pal.cp_menu_hover);
        }
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            cr.x + pad_c,
            text_base,
            cr.x + cr.w,
            label,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_bar_text,
        );
        st.hits.push(HitZone {
            rect: cr,
            id: cid,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        cx += cw;
    }

    // Refresh button
    let rel_r = Rect {
        x: reload_x,
        y: field_y,
        w: reload_w,
        h: field_h,
    };
    if st.hover.as_ref() == Some(&HitId::Refresh) {
        surf.fill_rect(rel_r.x, rel_r.y, rel_r.w, rel_r.h, pal.cp_menu_hover);
    }
    icons::draw_glyph(
        surf,
        GlyphKind::Refresh,
        rel_r.x as f32 + rel_r.w as f32 * 0.5,
        rel_r.y as f32 + rel_r.h as f32 * 0.5,
        11.0 * scale,
        pal.cp_glyph,
    );
    st.hits.push(HitZone {
        rect: rel_r,
        id: HitId::Refresh,
        cursor: CursorKind::Pointer,
        enabled: true,
    });

    // Search Control Panel box
    let sr = Rect {
        x: search_x,
        y: field_y,
        w: search_w,
        h: field_h,
    };
    surf.fill_rect(sr.x, sr.y, sr.w, sr.h, pal.cp_field);
    let sborder = if st.search_focused {
        pal.accent
    } else if st.hover.as_ref() == Some(&HitId::Search) {
        pal.cp_field_hover
    } else {
        pal.cp_field_border
    };
    surf.stroke_rect(sr.x, sr.y, sr.w, sr.h, t1, sborder);
    let shown = if st.search_text.is_empty() {
        "Search Control Panel"
    } else {
        st.search_text.as_str()
    };
    let scol = if st.search_text.is_empty() {
        pal.cp_dim
    } else {
        pal.cp_bar_text
    };
    let stx = sr.x + px(8.0, scale);
    let stw = text.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        stx,
        text_base,
        sr.x + sr.w - px(26.0, scale),
        shown,
        12.0,
        scale,
        FontRole::UiRegular,
        scol,
    );
    if st.search_focused {
        let caret_x = if st.search_text.is_empty() {
            stx
        } else {
            (stx + stw + t1).min(sr.x + sr.w - px(26.0, scale))
        };
        surf.fill_rect(
            caret_x,
            sr.y + px(4.0, scale),
            t1,
            sr.h - px(8.0, scale),
            pal.cp_bar_text,
        );
    }
    icons::draw_glyph(
        surf,
        GlyphKind::Search,
        (sr.x + sr.w - px(12.0, scale)) as f32,
        sr.y as f32 + sr.h as f32 * 0.5,
        11.0 * scale,
        pal.cp_dim,
    );
    st.hits.push(HitZone {
        rect: sr,
        id: HitId::Search,
        cursor: CursorKind::Text,
        enabled: true,
    });
}

fn render_menubar(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    bar_h: i32,
    menu_h: i32,
) {
    let pal = st.pal;
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let base_y = bar_h + (menu_h + asc - desc) / 2;
    let pad_x = px(7.0, scale);
    let mut x = px(4.0, scale);

    for (idx, title) in ["File", "Edit", "View", "Tools"].iter().enumerate() {
        let tw = text.measure_width(title, 12.0, scale, FontRole::UiRegular);
        let mr = Rect {
            x,
            y: bar_h,
            w: tw + pad_x * 2,
            h: menu_h - scale.round().max(1.0) as i32,
        };
        let mid = HitId::Menu(idx);
        if st.hover.as_ref() == Some(&mid) {
            surf.fill_rect(mr.x, mr.y, mr.w, mr.h, pal.cp_menu_hover);
        }
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            mr.x + pad_x,
            base_y,
            mr.x + mr.w,
            title,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_text,
        );
        st.menubar_rects.push(mr);
        st.hits.push(HitZone {
            rect: mr,
            id: mid,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        x += mr.w;
    }
}

fn render_sidebar(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    body_top: i32,
    side_w: i32,
    win_h: i32,
) {
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    surf.fill_rect(0, body_top, side_w, win_h - body_top, pal.cp_side);
    surf.fill_rect(side_w - t1, body_top, t1, win_h - body_top, pal.cp_side_line);

    let pad_l = px(18.0, scale);
    let pad_r = px(12.0, scale);
    let avail = side_w - pad_l - pad_r;
    let mut y = body_top + px(16.0, scale);
    let gap = px(10.0, scale);

    let mut links: Vec<(&str, HitId)> = vec![
        ("Control Panel Home", HitId::SideHome),
        ("Choose what the power buttons do", HitId::SideButtons),
    ];
    if st.laptop {
        links.push(("Choose what closing the lid does", HitId::SideLid));
    }
    links.push(("Choose when to turn off the display", HitId::SideDisplay));
    links.push(("Change when the computer sleeps", HitId::SideSleep));

    for (idx, (label, id)) in links.into_iter().enumerate() {
        let hovered = st.hover.as_ref() == Some(&id);
        let (lw, lh) = draw_wrapped(
            surf,
            text,
            pad_l,
            y,
            avail,
            label,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_link,
            hovered,
            body_top,
            win_h,
        );
        st.hits.push(HitZone {
            rect: Rect {
                x: pad_l,
                y,
                w: lw.max(px(60.0, scale)).min(avail),
                h: lh,
            },
            id,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        y += lh + gap;
        if idx == 0 {
            y += px(4.0, scale);
        }
    }

    // Bottom "See also" + "Sound"
    let (_, _, lh_line) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let step = lh_line + px(2.0, scale);
    let sound_y = (win_h - px(18.0, scale) - step).max(y + px(12.0, scale));
    let see_y = sound_y - step - px(8.0, scale);
    draw_wrapped(
        surf,
        text,
        pad_l,
        see_y,
        avail,
        "See also",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.cp_dim,
        false,
        body_top,
        win_h,
    );
    let snd_hover = st.hover.as_ref() == Some(&HitId::SideSound);
    let (sw, sh) = draw_wrapped(
        surf,
        text,
        pad_l,
        sound_y,
        avail,
        "Sound",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.cp_link,
        snd_hover,
        body_top,
        win_h,
    );
    st.hits.push(HitZone {
        rect: Rect {
            x: pad_l,
            y: sound_y,
            w: sw.max(px(40.0, scale)),
            h: sh,
        },
        id: HitId::SideSound,
        cursor: CursorKind::Pointer,
        enabled: true,
    });
}

fn draw_group_header(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    title: &str,
    scale: f32,
    pal: Palette,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let (asc, _desc, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let tw = text.measure_width(title, 12.0, scale, FontRole::UiRegular);
    let bw = surf.width();
    let bh = surf.height();
    if y + lh >= clip_top && y <= clip_bot {
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            x,
            y + asc,
            x + w,
            title,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_group,
        );
        let rx = x + tw + px(8.0, scale);
        let rw = (x + w - rx).max(0);
        if rw > 0 {
            let ry = y + lh / 2;
            surf.fill_rect(rx, ry, rw, scale.round().max(1.0) as i32, pal.cp_rule);
        }
    }
    lh
}

fn draw_info_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    msg: &str,
    warn: bool,
    scale: f32,
    pal: Palette,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pad_l = px(8.0, scale);
    let pad_r = px(10.0, scale);
    let pad_v = px(8.0, scale);
    let icon_box = px(20.0, scale);
    let gap = px(8.0, scale);
    let text_x = x + pad_l + icon_box + gap;
    let text_w = (w - pad_l - icon_box - gap - pad_r).max(60);
    let lines = wrap_lines(text, msg, text_w, 12.0, scale, FontRole::UiRegular);
    let (_, _, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let step = lh + px(2.0, scale);
    let box_h = pad_v * 2 + (lines.len() as i32 * step).max(icon_box);
    let t1 = scale.round().max(1.0) as i32;

    if y + box_h >= clip_top && y <= clip_bot {
        let top = y.max(clip_top);
        let bot = (y + box_h).min(clip_bot);
        if bot > top {
            surf.fill_rect(x, top, w, bot - top, pal.cp_info_bg);
        }
        surf.stroke_rect(x, y, w, box_h, t1, pal.cp_info_line);
        icons::draw_glyph(
            surf,
            if warn { GlyphKind::Warn } else { GlyphKind::Info },
            (x + pad_l + icon_box / 2) as f32,
            (y + pad_v + lh / 2) as f32,
            14.0 * scale,
            if warn { pal.cp_warn } else { pal.cp_link },
        );
        draw_wrapped(
            surf,
            text,
            text_x,
            y + pad_v,
            text_w,
            msg,
            12.0,
            scale,
            FontRole::UiRegular,
            if warn { pal.cp_warn } else { pal.cp_text },
            false,
            clip_top,
            clip_bot,
        );
    }
    box_h
}

fn draw_combo(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    id: HitId,
    enabled: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
) {
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let hovered = enabled && st.hover.as_ref() == Some(&id);
    if rect.y + rect.h >= clip_top && rect.y <= clip_bot {
        surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.field_bg);
        surf.stroke_rect(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            t1,
            if hovered {
                pal.field_border_hover
            } else {
                pal.field_border
            },
        );
        let arrow_w = px(22.0, scale);
        let bw = surf.width();
        let bh = surf.height();
        let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let base_y = rect.y + (rect.h + asc - desc) / 2;
        let max_tw = (rect.w - px(10.0, scale) - arrow_w).max(20);
        let shown = text.elide_right(label, max_tw, 12.0, scale, FontRole::UiRegular);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            rect.x + px(7.0, scale),
            base_y,
            rect.x + rect.w - arrow_w,
            &shown,
            12.0,
            scale,
            FontRole::UiRegular,
            if enabled {
                pal.field_text
            } else {
                pal.cp_text_disabled
            },
        );
        icons::draw_combo_arrow(
            surf,
            rect.x + rect.w - arrow_w / 2,
            rect.y + rect.h / 2,
            scale,
            if enabled {
                pal.cp_dim
            } else {
                pal.cp_glyph_off
            },
        );
    }
    st.hits.push(HitZone {
        rect,
        id,
        cursor: if enabled {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled,
    });
}

fn draw_button(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    id: HitId,
    default_btn: bool,
    enabled: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
) {
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let t2 = (2.0 * scale).round().max(2.0) as i32;
    let hovered = enabled && st.hover.as_ref() == Some(&id);
    if rect.y + rect.h >= clip_top && rect.y <= clip_bot {
        surf.fill_rect(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            if hovered { pal.btn_hover } else { pal.btn_bg },
        );
        if default_btn && enabled {
            surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, t2, pal.accent);
        } else {
            surf.stroke_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                t1,
                if hovered {
                    pal.cp_field_hover
                } else {
                    pal.btn_border
                },
            );
        }
        let bw = surf.width();
        let bh = surf.height();
        let tw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
        let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            rect.x + (rect.w - tw) / 2,
            rect.y + (rect.h + asc - desc) / 2,
            rect.x + rect.w,
            label,
            12.0,
            scale,
            FontRole::UiRegular,
            if enabled {
                pal.btn_text
            } else {
                pal.btn_disabled_text
            },
        );
    }
    st.hits.push(HitZone {
        rect,
        id,
        cursor: if enabled {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled,
    });
}

fn draw_heading(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    title: &str,
    sub: &str,
    scale: f32,
    pal: Palette,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let mut cy = y;
    let (_, h1) = draw_wrapped(
        surf,
        text,
        x,
        cy,
        w,
        title,
        15.0,
        scale,
        FontRole::UiRegular,
        pal.cp_heading,
        false,
        clip_top,
        clip_bot,
    );
    cy += h1;
    if !sub.is_empty() {
        cy += px(8.0, scale);
        let (_, h2) = draw_wrapped(
            surf,
            text,
            x,
            cy,
            w,
            sub,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_text,
            false,
            clip_top,
            clip_bot,
        );
        cy += h2;
    }
    cy += px(16.0, scale);
    cy - y
}

fn render_page(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    page_x: i32,
    body_top: i32,
    page_w: i32,
    win_h: i32,
) {
    let sb_w = px(14.0, scale);
    let pad_x = px(28.0, scale);
    let pad_top = px(18.0, scale);
    let x = page_x + pad_x;
    let w = (page_w - pad_x * 2 - if st.content_h > st.viewport_h { sb_w } else { 0 }).max(200);
    let start_y = body_top + pad_top - st.scroll_y;

    let end_y = match st.page {
        Page::Plans => render_plans_page(st, surf, text, scale, x, start_y, w, body_top, win_h),
        Page::Edit => render_edit_page(st, surf, text, scale, x, start_y, w, body_top, win_h),
        Page::Buttons => render_buttons_page(st, surf, text, scale, x, start_y, w, body_top, win_h),
        Page::Advanced => render_advanced_page(st, surf, text, scale, x, start_y, w, body_top, win_h),
    };

    st.content_h = (end_y - start_y) + pad_top * 2;
    let max_scroll = (st.content_h - st.viewport_h).max(0);
    if st.scroll_y > max_scroll {
        st.scroll_y = max_scroll;
    }
    let sx = page_x + page_w - sb_w;
    let min_hit_w = (14.0 * scale).round() as i32;
    st.body_sb = VScrollbar::compute(
        sx,
        body_top,
        sb_w,
        st.viewport_h,
        st.viewport_h,
        st.content_h,
        st.scroll_y,
        px(24.0, scale),
        min_hit_w,
    );
    if let Some(sb) = st.body_sb {
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, st.pal.scroll_track);
        let m = scale.round().max(1.0) as i32;
        let thumb_col = if st.sb_drag.is_some() {
            st.pal.scroll_handle_active
        } else if st.sb_hover {
            st.pal.scroll_handle_hover
        } else {
            st.pal.scroll_handle
        };
        surf.fill_rect(
            sb.track_x + m,
            sb.thumb_y,
            (sb.track_w - m * 2).max(1),
            sb.thumb_h,
            thumb_col,
        );
    }
}

fn render_plans_page(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    start_y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let mut y = start_y;
    y += draw_heading(
        surf,
        text,
        x,
        y,
        w,
        "Choose or customize a power plan",
        "A power plan is a collection of hardware and system settings (like display brightness, sleep, etc.) that manages how your computer uses power.",
        scale,
        pal,
        clip_top,
        clip_bot,
    );

    y += draw_group_header(surf, text, x, y, w, "Preferred plans", scale, pal, clip_top, clip_bot);
    y += px(10.0, scale);

    let active = st.plans.active.clone();

    let descs = [
        (
            "balanced",
            "Automatically balances performance with energy consumption on capable hardware.",
        ),
        (
            "power-saver",
            "Saves energy by reducing your computer's performance where possible.",
        ),
        (
            "performance",
            "Favors performance, but may use more energy.",
        ),
        (
            "max-performance",
            "Never sleeps, never turns off display or hard disks, never returns to login screen — uninterrupted maximum performance.",
        ),
    ];
    for (name, desc) in descs {
        let is_act = active.as_deref() == Some(name);
        y += render_plan_row(st, surf, text, scale, x, y, w, name, desc, true, is_act, clip_top, clip_bot);
    }

    // Optional verified Cooling section
    if st.cooling.fan_boost_available || st.cooling.vendor_fan.available {
        y += px(14.0, scale);
        y += draw_group_header(surf, text, x, y, w, "Cooling", scale, pal, clip_top, clip_bot);
        y += px(8.0, scale);
        if st.cooling.fan_boost_available {
            let fb_mode = st
                .settings
                .get("fan_boost")
                .and_then(Value::as_str)
                .unwrap_or("auto");
            let checked = fb_mode == "on" || (fb_mode != "off" && st.cooling.fan_boost_active);
            let cb_sz = px(14.0, scale);
            let (asc, _, lh_b) = text.line_metrics(12.0, scale, FontRole::UiBold);
            if y + lh_b >= clip_top && y <= clip_bot {
                icons::draw_checkbox(
                    surf,
                    x,
                    y + (lh_b - cb_sz) / 2,
                    cb_sz,
                    scale,
                    checked,
                    true,
                    pal.accent,
                    pal.radio_border,
                    pal.field_bg,
                );
                let bw = surf.width();
                let bh = surf.height();
                text.draw_line_bgra(
                    surf.pixels_mut(),
                    bw,
                    bh,
                    x + cb_sz + px(8.0, scale),
                    y + asc,
                    x + w,
                    "Fan boost (maximum cooling speed on verified hwmon control)",
                    12.0,
                    scale,
                    FontRole::UiBold,
                    pal.cp_text,
                );
            }
            st.hits.push(HitZone {
                rect: Rect {
                    x,
                    y,
                    w: w.min(px(440.0, scale)),
                    h: lh_b.max(cb_sz),
                },
                id: HitId::FanBoostCheck,
                cursor: CursorKind::Pointer,
                enabled: true,
            });
            y += lh_b + px(10.0, scale);
        }
        if st.cooling.vendor_fan.available {
            let row_h = px(24.0, scale);
            let lbl = "Laptop fan mode (lg-laptop):";
            let lw = text.measure_width(lbl, 12.0, scale, FontRole::UiRegular);
            let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let bw = surf.width();
            let bh = surf.height();
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                x,
                y + (row_h + asc - desc) / 2,
                x + w,
                lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_text,
            );
            if st.cooling.vendor_fan.writable {
                let vmode = st
                    .settings
                    .get("vendor_fan_mode")
                    .and_then(Value::as_str)
                    .unwrap_or("auto");
                let vlabel = vendor_mode_label(vmode);
                draw_combo(
                    st,
                    surf,
                    text,
                    Rect {
                        x: x + lw + px(12.0, scale),
                        y,
                        w: px(200.0, scale),
                        h: row_h,
                    },
                    vlabel,
                    HitId::VendorFanCombo,
                    true,
                    scale,
                    clip_top,
                    clip_bot,
                );
            } else {
                let ro = format!(
                    "{} (read-only)",
                    st.cooling
                        .vendor_fan
                        .mode_name
                        .as_deref()
                        .unwrap_or("unknown")
                );
                text.draw_line_bgra(
                    surf.pixels_mut(),
                    bw,
                    bh,
                    x + lw + px(12.0, scale),
                    y + (row_h + asc - desc) / 2,
                    x + w,
                    &ro,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_dim,
                );
            }
            y += row_h + px(8.0, scale);
        }
    }

    if let Some(ref err) = st.result_error {
        y += px(10.0, scale);
        let (_, eh) = draw_wrapped(
            surf,
            text,
            x,
            y,
            w,
            err,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_warn,
            false,
            clip_top,
            clip_bot,
        );
        y += eh;
    }

    // Honest hardware info box
    y += px(18.0, scale);
    let (info_msg, is_warn) = build_honest_text(&st.plans, &st.cooling);
    y += draw_info_box(surf, text, x, y, w, &info_msg, is_warn, scale, pal, clip_top, clip_bot);
    y
}

fn render_plan_row(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    name: &str,
    description: &str,
    offered: bool,
    active: bool,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let (asc, _desc, lh) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let radio_cx = x as f32 + 8.0 * scale;
    let radio_cy = y as f32 + lh as f32 * 0.5;
    let title = if name == "balanced" {
        format!("{} (recommended)", plan_text(name))
    } else {
        plan_text(name).to_string()
    };

    let radio_id = HitId::PlanRadio(name.to_string());
    let edit_id = HitId::PlanEdit(name.to_string());
    let link_text = "Change plan settings";
    let link_w = text.measure_width(link_text, 12.0, scale, FontRole::UiRegular);
    let link_x = x + w - link_w;

    if y + lh >= clip_top && y <= clip_bot {
        icons::draw_radio(
            surf,
            radio_cx,
            radio_cy,
            scale,
            active,
            offered,
            pal.accent,
            pal.radio_border,
            pal.cp_text_disabled,
            pal.radio_disabled_bg,
        );
        let bw = surf.width();
        let bh = surf.height();
        let label_x = x + px(22.0, scale);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            label_x,
            y + asc,
            link_x - px(12.0, scale),
            &title,
            12.0,
            scale,
            FontRole::UiBold,
            if offered {
                pal.cp_text
            } else {
                pal.cp_text_disabled
            },
        );
        let link_hover = offered && st.hover.as_ref() == Some(&edit_id);
        let (asc_r, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            link_x,
            y + asc_r,
            x + w,
            link_text,
            12.0,
            scale,
            FontRole::UiRegular,
            if offered {
                pal.cp_link
            } else {
                pal.cp_text_disabled
            },
        );
        if link_hover {
            let uy = y + asc_r + px(2.0, scale);
            surf.fill_rect(link_x, uy, link_w, scale.round().max(1.0) as i32, pal.cp_link);
        }
    }

    let title_w = text.measure_width(&title, 12.0, scale, FontRole::UiBold);
    st.hits.push(HitZone {
        rect: Rect {
            x,
            y,
            w: px(22.0, scale) + title_w + px(6.0, scale),
            h: lh + px(2.0, scale),
        },
        id: radio_id,
        cursor: if offered {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled: offered,
    });
    st.hits.push(HitZone {
        rect: Rect {
            x: link_x,
            y,
            w: link_w,
            h: lh + px(2.0, scale),
        },
        id: edit_id,
        cursor: if offered {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled: offered,
    });

    let mut cy = y + lh + px(2.0, scale);
    let full_desc = if offered {
        description.to_string()
    } else {
        format!("{description} Not offered on this PC.")
    };
    let indent = px(22.0, scale);
    let (_, dh) = draw_wrapped(
        surf,
        text,
        x + indent,
        cy,
        w - indent,
        &full_desc,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.cp_dim,
        false,
        clip_top,
        clip_bot,
    );
    cy += dh + px(12.0, scale);
    cy - y
}

fn build_honest_text(info: &PlansInfo, cooling: &CoolingState) -> (String, bool) {
    let mut parts = Vec::new();
    let mut is_warn = false;
    if let Some(ref err) = info.error {
        parts.push(format!(
            "power-profiles-daemon did not answer ({err}); plans still control display, sleep, lock screen, drive spindown, and cooling locally."
        ));
        is_warn = true;
    } else if info.only_placeholder() {
        if !Path::new("/sys/devices/system/cpu/cpu0/cpufreq").is_dir() {
            parts.push(
                "CPU clock speed stays at firmware speed on this PC (no CPU frequency driver; power-profiles-daemon uses its placeholder driver), while High performance and Maximum performance still control display, sleep, lock screen, drive spindown, and fan/cooling behavior cleanly."
                    .to_string(),
            );
        } else {
            parts.push(
                "power-profiles-daemon uses its placeholder driver on this PC, so CPU clock speed stays at firmware speed while High performance and Maximum performance still control display, sleep, lock screen, drive spindown, and fan/cooling behavior cleanly."
                    .to_string(),
            );
        }
    }
    if cooling.platform_profile.available {
        let cur = cooling
            .platform_profile
            .current
            .as_deref()
            .unwrap_or("unknown");
        let ch = if cooling.platform_profile.choices.is_empty() {
            "none".to_string()
        } else {
            cooling.platform_profile.choices.join(", ")
        };
        parts.push(format!("Cooling profile: {cur} (choices: {ch})."));
    }
    parts.push(
        "Each power plan keeps its own display, sleep, lock screen, and drive spindown settings (plugged in and on battery)."
            .to_string(),
    );
    (parts.join(" "), is_warn)
}

fn render_source_headers(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    col_bat_x: i32,
    col_ac_x: i32,
    y: i32,
    scale: f32,
    pal: Palette,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let row_h = px(22.0, scale);
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let base_y = y + (row_h + asc - desc) / 2;
    if y + row_h >= clip_top && y <= clip_bot {
        for (cx, kind, lbl) in [
            (col_bat_x, GlyphKind::Battery, "On battery"),
            (col_ac_x, GlyphKind::Plug, "Plugged in"),
        ] {
            icons::draw_glyph(
                surf,
                kind,
                (cx + px(11.0, scale)) as f32,
                (y + row_h / 2) as f32,
                16.0 * scale,
                pal.cp_text,
            );
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                cx + px(26.0, scale),
                base_y,
                cx + px(160.0, scale),
                lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_text,
            );
        }
    }
    row_h + px(10.0, scale)
}

fn render_edit_page(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    start_y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let plan_name = plan_text(&st.edit_draft.plan);
    let heading = format!("Change settings for the plan: {plan_name}");
    let mut y = start_y;
    y += draw_heading(
        surf,
        text,
        x,
        y,
        w,
        &heading,
        "Choose the sleep and display settings that you want your computer to use.",
        scale,
        pal,
        clip_top,
        clip_bot,
    );

    let row_h = px(26.0, scale);
    let row_gap = px(14.0, scale);
    let icon_col = px(34.0, scale);
    let label_col = px(185.0, scale);
    let combo_x = x + icon_col + label_col;
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    if st.laptop {
        let cw = px(160.0, scale);
        let col_bat_x = combo_x;
        let col_ac_x = combo_x + cw + px(14.0, scale);
        y += render_source_headers(surf, text, col_bat_x, col_ac_x, y, scale, pal, clip_top, clip_bot);

        // Display off row
        if y + row_h >= clip_top && y <= clip_bot {
            icons::draw_glyph(surf, GlyphKind::Monitor, (x + px(11.0, scale)) as f32, (y + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
            text.draw_line_bgra(surf.pixels_mut(), bw, bh, x + icon_col, y + (row_h + asc - desc) / 2, combo_x - px(8.0, scale), "Turn off the display:", 12.0, scale, FontRole::UiRegular, pal.cp_text);
        }
        let d_bat = power::time_text(st.edit_draft.display_off_battery);
        let d_ac = power::time_text(st.edit_draft.display_off);
        draw_combo(st, surf, text, Rect { x: col_bat_x, y, w: cw, h: row_h }, &d_bat, HitId::EditDisplayBatteryCombo, true, scale, clip_top, clip_bot);
        draw_combo(st, surf, text, Rect { x: col_ac_x, y, w: cw, h: row_h }, &d_ac, HitId::EditDisplayCombo, true, scale, clip_top, clip_bot);
        y += row_h + row_gap;

        // Sleep row
        let can_sleep = st.can_sleep;
        if y + row_h >= clip_top && y <= clip_bot {
            icons::draw_glyph(surf, GlyphKind::Moon, (x + px(11.0, scale)) as f32, (y + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
            text.draw_line_bgra(surf.pixels_mut(), bw, bh, x + icon_col, y + (row_h + asc - desc) / 2, combo_x - px(8.0, scale), "Put the computer to sleep:", 12.0, scale, FontRole::UiRegular, pal.cp_text);
        }
        let s_bat = power::time_text(st.edit_draft.sleep_after_battery);
        let s_ac = power::time_text(st.edit_draft.sleep_after);
        draw_combo(st, surf, text, Rect { x: col_bat_x, y, w: cw, h: row_h }, &s_bat, HitId::EditSleepBatteryCombo, can_sleep, scale, clip_top, clip_bot);
        draw_combo(st, surf, text, Rect { x: col_ac_x, y, w: cw, h: row_h }, &s_ac, HitId::EditSleepCombo, can_sleep, scale, clip_top, clip_bot);
        y += row_h + row_gap;

        if st.has_method {
            if y + row_h >= clip_top && y <= clip_bot {
                icons::draw_glyph(surf, GlyphKind::Sun, (x + px(11.0, scale)) as f32, (y + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                text.draw_line_bgra(surf.pixels_mut(), bw, bh, x + icon_col, y + (row_h + asc - desc) / 2, combo_x - px(8.0, scale), "Turn the display off by:", 12.0, scale, FontRole::UiRegular, pal.cp_text);
            }
            let mtxt = method_label(&st.edit_draft.display_method);
            draw_combo(st, surf, text, Rect { x: col_bat_x, y, w: cw * 2 + px(14.0, scale), h: row_h }, mtxt, HitId::EditMethodCombo, true, scale, clip_top, clip_bot);
            y += row_h + row_gap;
        }

        // Battery saver group
        if !st.plans.offered.is_empty() || power::which(&power::ppd_tool()).is_some() {
            y += px(8.0, scale);
            y += draw_group_header(surf, text, x, y, w, "Battery saver", scale, pal, clip_top, clip_bot);
            y += px(12.0, scale);
            let offered_saver = st.plans.offered.iter().any(|p| p == "power-saver");
            let s_lbl = "Turn battery saver on automatically at:";
            let slw = text.measure_width(s_lbl, 12.0, scale, FontRole::UiRegular);
            if y + row_h >= clip_top && y <= clip_bot {
                icons::draw_glyph(surf, GlyphKind::Battery, (x + px(11.0, scale)) as f32, (y + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                text.draw_line_bgra(surf.pixels_mut(), bw, bh, x + icon_col, y + (row_h + asc - desc) / 2, x + w, s_lbl, 12.0, scale, FontRole::UiRegular, pal.cp_text);
            }
            let thr_txt = if st.edit_draft.saver_threshold <= 0 {
                "Never".to_string()
            } else {
                format!("{}%", st.edit_draft.saver_threshold)
            };
            draw_combo(
                st,
                surf,
                text,
                Rect {
                    x: x + icon_col + slw + px(12.0, scale),
                    y,
                    w: px(150.0, scale),
                    h: row_h,
                },
                &thr_txt,
                HitId::EditSaverCombo,
                offered_saver,
                scale,
                clip_top,
                clip_bot,
            );
            y += row_h + px(8.0, scale);

            let bat = &st.upower.battery;
            let now_txt = if bat.present {
                let pct_s = bat
                    .percent
                    .map(|p| format!("{:.0}", p))
                    .unwrap_or_else(|| "?".into());
                let st_s = bat.state.as_deref().unwrap_or("unknown");
                format!("Battery now: {pct_s}% ({st_s}).")
            } else {
                "No battery reported by UPower.".to_string()
            };
            let saver_note = if offered_saver {
                format!("{now_txt} Battery saver switches to the Power saver plan while on battery and back to the plan you had when you plug in.")
            } else {
                format!("{now_txt} Battery saver is not available: power-profiles-daemon offers no Power saver plan.")
            };
            let (_, nh) = draw_wrapped(surf, text, x, y, w, &saver_note, 12.0, scale, FontRole::UiRegular, pal.cp_dim, false, clip_top, clip_bot);
            y += nh + px(12.0, scale);
        }

        // Auto-profile checkbox
        let cb_sz = px(14.0, scale);
        let (asc_b, _, lh_b) = text.line_metrics(12.0, scale, FontRole::UiBold);
        let checked = st.edit_draft.ac_battery_auto_profile;
        if y + lh_b >= clip_top && y <= clip_bot {
            icons::draw_checkbox(surf, x, y + (lh_b - cb_sz) / 2, cb_sz, scale, checked, true, pal.accent, pal.radio_border, pal.field_bg);
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                x + cb_sz + px(8.0, scale),
                y + asc_b,
                x + w,
                "Auto-switch to 60 Hz & Power saver on battery (restore previous rate & plan on AC)",
                12.0,
                scale,
                FontRole::UiBold,
                pal.cp_text,
            );
        }
        st.hits.push(HitZone {
            rect: Rect { x, y, w, h: lh_b.max(cb_sz) },
            id: HitId::EditAutoProfileCheck,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        y += lh_b + px(8.0, scale);
    } else {
        // Desktop layout (exact 1:1 match with nfua-power-edit-dark.png)
        let cw = px(190.0, scale);
        if y + row_h >= clip_top && y <= clip_bot {
            icons::draw_glyph(surf, GlyphKind::Monitor, (x + px(11.0, scale)) as f32, (y + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
            text.draw_line_bgra(surf.pixels_mut(), bw, bh, x + icon_col, y + (row_h + asc - desc) / 2, combo_x - px(8.0, scale), "Turn off the display:", 12.0, scale, FontRole::UiRegular, pal.cp_text);
        }
        let d_txt = power::time_text(st.edit_draft.display_off);
        draw_combo(st, surf, text, Rect { x: combo_x, y, w: cw, h: row_h }, &d_txt, HitId::EditDisplayCombo, true, scale, clip_top, clip_bot);
        y += row_h + row_gap;

        let can_sleep = st.can_sleep;
        if y + row_h >= clip_top && y <= clip_bot {
            icons::draw_glyph(surf, GlyphKind::Moon, (x + px(11.0, scale)) as f32, (y + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
            text.draw_line_bgra(surf.pixels_mut(), bw, bh, x + icon_col, y + (row_h + asc - desc) / 2, combo_x - px(8.0, scale), "Put the computer to sleep:", 12.0, scale, FontRole::UiRegular, pal.cp_text);
        }
        let s_txt = power::time_text(st.edit_draft.sleep_after);
        draw_combo(st, surf, text, Rect { x: combo_x, y, w: cw, h: row_h }, &s_txt, HitId::EditSleepCombo, can_sleep, scale, clip_top, clip_bot);
        y += row_h + row_gap;

        if st.has_method {
            if y + row_h >= clip_top && y <= clip_bot {
                icons::draw_glyph(surf, GlyphKind::Sun, (x + px(11.0, scale)) as f32, (y + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                text.draw_line_bgra(surf.pixels_mut(), bw, bh, x + icon_col, y + (row_h + asc - desc) / 2, combo_x - px(8.0, scale), "Turn the display off by:", 12.0, scale, FontRole::UiRegular, pal.cp_text);
            }
            let mtxt = method_label(&st.edit_draft.display_method);
            let mw = (x + w - combo_x).min(px(530.0, scale)).max(cw);
            draw_combo(st, surf, text, Rect { x: combo_x, y, w: mw, h: row_h }, mtxt, HitId::EditMethodCombo, true, scale, clip_top, clip_bot);
            y += row_h + row_gap;
        }
    }

    if !st.can_sleep {
        let msg = format!(
            "This PC cannot sleep (logind CanSuspend = {}).",
            power::can("suspend")
        );
        let (_, nh) = draw_wrapped(surf, text, x, y, w, &msg, 12.0, scale, FontRole::UiRegular, pal.cp_dim, false, clip_top, clip_bot);
        y += nh + px(8.0, scale);
    }

    y += px(8.0, scale);
    // Restore default settings link
    let rest_hover = st.hover.as_ref() == Some(&HitId::EditRestoreDefaults);
    let (rw, rh) = draw_wrapped(
        surf,
        text,
        x,
        y,
        w,
        "Restore default settings for this plan",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.cp_link,
        rest_hover,
        clip_top,
        clip_bot,
    );
    st.hits.push(HitZone {
        rect: Rect { x, y, w: rw, h: rh },
        id: HitId::EditRestoreDefaults,
        cursor: CursorKind::Pointer,
        enabled: true,
    });
    y += rh + px(10.0, scale);

    // Change advanced power settings link
    let adv_hover = st.hover.as_ref() == Some(&HitId::EditOpenAdvanced);
    let (aw, ah) = draw_wrapped(
        surf,
        text,
        x,
        y,
        w,
        "Change advanced power settings",
        12.0,
        scale,
        FontRole::UiRegular,
        pal.cp_link,
        adv_hover,
        clip_top,
        clip_bot,
    );
    st.hits.push(HitZone {
        rect: Rect { x, y, w: aw, h: ah },
        id: HitId::EditOpenAdvanced,
        cursor: CursorKind::Pointer,
        enabled: true,
    });
    y += ah + px(16.0, scale);

    let note = format!(
        "These times apply to the {plan_name} plan (plugged in and on battery). The display is turned off and the PC sleeps only after that much time without keyboard or mouse input; Never leaves the screen and the PC on."
    );
    let (_, nh) = draw_wrapped(surf, text, x, y, w, &note, 12.0, scale, FontRole::UiRegular, pal.cp_dim, false, clip_top, clip_bot);
    y += nh;

    y += render_save_row(st, surf, text, scale, x, y, w, clip_top, clip_bot);
    y
}

fn render_buttons_page(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    start_y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let mut y = start_y;
    y += draw_heading(
        surf,
        text,
        x,
        y,
        w,
        "Define power buttons and turn on password protection",
        "Choose the power settings that you want for your computer. The changes you make to the settings on this page apply to all of your power plans.",
        scale,
        pal,
        clip_top,
        clip_bot,
    );

    let grp = if st.laptop {
        "Power and sleep buttons and lid settings"
    } else {
        "Power and sleep buttons settings"
    };
    y += draw_group_header(surf, text, x, y, w, grp, scale, pal, clip_top, clip_bot);
    y += px(12.0, scale);

    let row_h = px(26.0, scale);
    let row_gap = px(14.0, scale);
    let icon_col = px(34.0, scale);
    let label_col = px(205.0, scale);
    let combo_x = x + icon_col + label_col;
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    if st.laptop {
        let cw = px(185.0, scale);
        let col_bat_x = combo_x;
        let col_ac_x = combo_x + cw + px(14.0, scale);
        y += render_source_headers(surf, text, col_bat_x, col_ac_x, y, scale, pal, clip_top, clip_bot);

        let rows = [
            (
                GlyphKind::PowerButton,
                "When I press the power button:",
                action_text(&st.buttons_draft.button_battery),
                action_text(&st.buttons_draft.button),
                HitId::BtnPowerBatteryCombo,
                HitId::BtnPowerCombo,
            ),
            (
                GlyphKind::Moon,
                "When I press the sleep button:",
                action_text(&st.buttons_draft.sleep_button_battery),
                action_text(&st.buttons_draft.sleep_button),
                HitId::BtnSleepBatteryCombo,
                HitId::BtnSleepCombo,
            ),
            (
                GlyphKind::Lid,
                "When I close the lid:",
                action_text(&st.buttons_draft.lid_battery),
                action_text(&st.buttons_draft.lid),
                HitId::BtnLidBatteryCombo,
                HitId::BtnLidCombo,
            ),
        ];
        for (kind, lbl, bat_txt, ac_txt, bat_id, ac_id) in rows {
            if y + row_h >= clip_top && y <= clip_bot {
                icons::draw_glyph(surf, kind, (x + px(11.0, scale)) as f32, (y + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                text.draw_line_bgra(surf.pixels_mut(), bw, bh, x + icon_col, y + (row_h + asc - desc) / 2, combo_x - px(8.0, scale), lbl, 12.0, scale, FontRole::UiRegular, pal.cp_text);
            }
            draw_combo(st, surf, text, Rect { x: col_bat_x, y, w: cw, h: row_h }, bat_txt, bat_id, true, scale, clip_top, clip_bot);
            draw_combo(st, surf, text, Rect { x: col_ac_x, y, w: cw, h: row_h }, ac_txt, ac_id, true, scale, clip_top, clip_bot);
            y += row_h + row_gap;
        }
    } else {
        let cw = px(220.0, scale);
        let rows = [
            (
                GlyphKind::PowerButton,
                "When I press the power button:",
                action_text(&st.buttons_draft.button),
                HitId::BtnPowerCombo,
            ),
            (
                GlyphKind::Moon,
                "When I press the sleep button:",
                action_text(&st.buttons_draft.sleep_button),
                HitId::BtnSleepCombo,
            ),
        ];
        for (kind, lbl, val_txt, id) in rows {
            if y + row_h >= clip_top && y <= clip_bot {
                icons::draw_glyph(surf, kind, (x + px(11.0, scale)) as f32, (y + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                text.draw_line_bgra(surf.pixels_mut(), bw, bh, x + icon_col, y + (row_h + asc - desc) / 2, combo_x - px(8.0, scale), lbl, 12.0, scale, FontRole::UiRegular, pal.cp_text);
            }
            draw_combo(st, surf, text, Rect { x: combo_x, y, w: cw, h: row_h }, val_txt, id, true, scale, clip_top, clip_bot);
            y += row_h + row_gap;
        }
    }

    // Password protection on wakeup
    y += px(8.0, scale);
    y += draw_group_header(surf, text, x, y, w, "Password protection on wakeup", scale, pal, clip_top, clip_bot);
    y += px(12.0, scale);

    let (asc_b, _, lh_b) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let pw_opts = [
        (
            true,
            "Require a password (recommended)",
            "When your computer wakes from sleep, no one can use it without entering the correct password to unlock it.",
        ),
        (
            false,
            "Don't require a password",
            "When your computer wakes from sleep, anyone near it can use it: the desktop is not locked.",
        ),
    ];
    for (val, title, sub) in pw_opts {
        let checked = st.buttons_draft.wakeup_password == val;
        if y + lh_b >= clip_top && y <= clip_bot {
            icons::draw_radio(
                surf,
                x as f32 + 8.0 * scale,
                y as f32 + lh_b as f32 * 0.5,
                scale,
                checked,
                true,
                pal.accent,
                pal.radio_border,
                pal.cp_text_disabled,
                pal.radio_disabled_bg,
            );
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                x + px(22.0, scale),
                y + asc_b,
                x + w,
                title,
                12.0,
                scale,
                FontRole::UiBold,
                pal.cp_text,
            );
        }
        let tw = text.measure_width(title, 12.0, scale, FontRole::UiBold);
        st.hits.push(HitZone {
            rect: Rect {
                x,
                y,
                w: px(22.0, scale) + tw + px(8.0, scale),
                h: lh_b + px(2.0, scale),
            },
            id: HitId::PwRadio(val),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        y += lh_b + px(2.0, scale);
        let indent = px(22.0, scale);
        let (_, sh) = draw_wrapped(surf, text, x + indent, y, w - indent, sub, 12.0, scale, FontRole::UiRegular, pal.cp_dim, false, clip_top, clip_bot);
        y += sh + px(8.0, scale);
    }

    // Who handles the power button now
    y += px(12.0, scale);
    y += draw_group_header(surf, text, x, y, w, "Who handles the power button now", scale, pal, clip_top, clip_bot);
    y += px(10.0, scale);

    let by = st
        .outside
        .get("power_key_handled_by")
        .and_then(Value::as_str);
    match by {
        Some(power::APP) => {
            let pid = st
                .outside
                .get("inhibitor_pid")
                .and_then(Value::as_u64)
                .map(|p| p.to_string())
                .unwrap_or_else(|| "?".into());
            let msg = format!("Power Options handles the power button (handler pid {pid}).");
            let (_, mh) = draw_wrapped(surf, text, x, y, w, &msg, 12.0, scale, FontRole::UiRegular, pal.cp_ok, false, clip_top, clip_bot);
            y += mh;
        }
        Some(power::XFPM) => {
            let msg = "Xfce Power Manager still handles the power button: these settings take effect after the switch-over (install.py).";
            let (_, mh) = draw_wrapped(surf, text, x, y, w, msg, 12.0, scale, FontRole::UiRegular, pal.cp_text, false, clip_top, clip_bot);
            y += mh;
        }
        Some(other) => {
            let msg = format!("{other} holds the power button.");
            let (_, mh) = draw_wrapped(surf, text, x, y, w, &msg, 12.0, scale, FontRole::UiRegular, pal.cp_text, false, clip_top, clip_bot);
            y += mh;
        }
        None => {
            let msg = "Nothing holds the power button: pressing it now switches the PC off at once (logind's own default).";
            y += draw_info_box(surf, text, x, y, w, msg, true, scale, pal, clip_top, clip_bot);
        }
    }

    y += px(8.0, scale);
    let note = "\"Ask what to do\" opens the taskbar's Shut Down box. \"Shut down\" gives the 5-second notice with Cancel first. Holding the power button down for several seconds still switches the PC off in the hardware.";
    let (_, nh) = draw_wrapped(surf, text, x, y, w, note, 12.0, scale, FontRole::UiRegular, pal.cp_dim, false, clip_top, clip_bot);
    y += nh;

    y += render_save_row(st, surf, text, scale, x, y, w, clip_top, clip_bot);
    y
}

fn render_advanced_page(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    start_y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let mut y = start_y;
    y += draw_heading(
        surf,
        text,
        x,
        y,
        w,
        "Advanced power settings",
        "Select the power plan that you want to customize, and then choose settings that reflect how you want your computer to manage power.",
        scale,
        pal,
        clip_top,
        clip_bot,
    );

    let row_h = px(26.0, scale);
    let active_suffix = if st.plans.active.as_deref() == Some(st.adv_plan.as_str()) {
        " [Active]"
    } else {
        ""
    };
    let plan_combo_label = format!("{}{}", plan_text(&st.adv_plan), active_suffix);
    draw_combo(
        st,
        surf,
        text,
        Rect {
            x,
            y,
            w: px(280.0, scale),
            h: row_h,
        },
        &plan_combo_label,
        HitId::AdvPlanCombo,
        true,
        scale,
        clip_top,
        clip_bot,
    );
    y += row_h + px(12.0, scale);

    // Tree rows specification
    struct TreeItem {
        key: &'static str,
        label: String,
        value: String,
        editable: bool,
    }
    struct TreeGroup {
        id: &'static str,
        title: &'static str,
        items: Vec<TreeItem>,
    }

    let adv_active = st.adv_plan_is_active();
    let hdd_items = vec![TreeItem {
        key: "hdd_spindown",
        label: if adv_active {
            "Turn off hard disk after".into()
        } else {
            "Turn off hard disk after (set when this plan is chosen)".into()
        },
        value: power::time_text(st.edit_draft.hdd_spindown),
        editable: adv_active,
    }];

    let mut display_items = vec![TreeItem {
        key: "display_off",
        label: "Turn off display after (Plugged in)".into(),
        value: power::time_text(st.edit_draft.display_off),
        editable: true,
    }];
    if st.laptop {
        display_items.push(TreeItem {
            key: "display_off_battery",
            label: "Turn off display after (On battery)".into(),
            value: power::time_text(st.edit_draft.display_off_battery),
            editable: true,
        });
    }
    display_items.push(TreeItem {
        key: "display_method",
        label: "Display power-off method".into(),
        value: if st.edit_draft.display_method == "brightness" {
            "Brightness to 0".into()
        } else {
            "Signal off (DPMS)".into()
        },
        editable: st.has_method,
    });

    let mut sleep_items = vec![TreeItem {
        key: "sleep_after",
        label: "Sleep after (Plugged in)".into(),
        value: power::time_text(st.edit_draft.sleep_after),
        editable: st.can_sleep,
    }];
    if st.laptop {
        sleep_items.push(TreeItem {
            key: "sleep_after_battery",
            label: "Sleep after (On battery)".into(),
            value: power::time_text(st.edit_draft.sleep_after_battery),
            editable: st.can_sleep,
        });
    }
    sleep_items.push(TreeItem {
        key: "wakeup_password",
        label: "Require a password on wakeup".into(),
        value: if st.buttons_draft.wakeup_password {
            "Yes".into()
        } else {
            "No".into()
        },
        editable: true,
    });
    sleep_items.push(TreeItem {
        key: "lock_on_idle",
        label: if adv_active {
            "Lock screen on idle".into()
        } else {
            "Lock screen on idle (set when this plan is chosen)".into()
        },
        value: if st.edit_draft.lock_on_idle {
            "Yes".into()
        } else {
            "No".into()
        },
        editable: adv_active,
    });

    let mut btn_items = vec![
        TreeItem {
            key: "button",
            label: "Power button action (Plugged in)".into(),
            value: action_text(&st.buttons_draft.button).into(),
            editable: true,
        },
        TreeItem {
            key: "sleep_button",
            label: "Sleep button action (Plugged in)".into(),
            value: action_text(&st.buttons_draft.sleep_button).into(),
            editable: true,
        },
    ];
    if st.laptop {
        btn_items.push(TreeItem {
            key: "lid",
            label: "Lid close action (Plugged in)".into(),
            value: action_text(&st.buttons_draft.lid).into(),
            editable: true,
        });
        btn_items.push(TreeItem {
            key: "lid_battery",
            label: "Lid close action (On battery)".into(),
            value: action_text(&st.buttons_draft.lid_battery).into(),
            editable: true,
        });
    }

    let cooling_items = vec![
        TreeItem {
            key: "cooling_profile",
            label: "ACPI platform profile".into(),
            value: st
                .cooling
                .platform_profile
                .current
                .clone()
                .unwrap_or_else(|| "Not exposed".into()),
            editable: st.cooling.platform_profile.available && st.cooling.platform_profile.writable,
        },
        TreeItem {
            key: "fan_boost",
            label: "Verified hwmon fan boost".into(),
            value: st
                .settings
                .get("fan_boost")
                .and_then(Value::as_str)
                .unwrap_or("auto")
                .to_string(),
            editable: st.cooling.fan_boost_available,
        },
    ];

    let mut groups = vec![
        TreeGroup {
            id: "hard_disk",
            title: "Hard disk",
            items: hdd_items,
        },
        TreeGroup {
            id: "display",
            title: "Display",
            items: display_items,
        },
        TreeGroup {
            id: "sleep",
            title: "Sleep",
            items: sleep_items,
        },
        TreeGroup {
            id: "buttons",
            title: "Power buttons and lid",
            items: btn_items,
        },
        TreeGroup {
            id: "cooling",
            title: "Cooling and fan profile",
            items: cooling_items,
        },
    ];
    if st.laptop {
        groups.push(TreeGroup {
            id: "battery",
            title: "Battery",
            items: vec![
                TreeItem {
                    key: "saver_threshold",
                    label: "Battery saver auto-threshold".into(),
                    value: if st.edit_draft.saver_threshold <= 0 {
                        "Never".into()
                    } else {
                        format!("{}%", st.edit_draft.saver_threshold)
                    },
                    editable: true,
                },
                TreeItem {
                    key: "ac_battery_auto_profile",
                    label: "Auto-switch to 60 Hz on battery".into(),
                    value: if st.edit_draft.ac_battery_auto_profile {
                        "On".into()
                    } else {
                        "Off".into()
                    },
                    editable: true,
                },
            ],
        });
    }

    let tree_row_h = px(24.0, scale);
    let mut total_rows = 0i32;
    for g in &groups {
        total_rows += 1;
        if st.adv_expanded.contains(g.id) {
            total_rows += g.items.len() as i32;
        }
    }
    let tree_h = (total_rows * tree_row_h + px(12.0, scale)).max(px(260.0, scale));
    let tree_rect = Rect {
        x,
        y,
        w,
        h: tree_h,
    };

    if tree_rect.y + tree_rect.h >= clip_top && tree_rect.y <= clip_bot {
        surf.fill_rect(tree_rect.x, tree_rect.y, tree_rect.w, tree_rect.h, pal.cp_field);
        surf.stroke_rect(
            tree_rect.x,
            tree_rect.y,
            tree_rect.w,
            tree_rect.h,
            t1,
            pal.cp_field_border,
        );
    }

    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let mut ty = tree_rect.y + px(6.0, scale);

    for g in &groups {
        let expanded = st.adv_expanded.contains(g.id);
        let gid = HitId::AdvToggleGroup(g.id.to_string());
        let gr = Rect {
            x: tree_rect.x + t1,
            y: ty,
            w: tree_rect.w - t1 * 2,
            h: tree_row_h,
        };
        if gr.y + gr.h >= clip_top && gr.y <= clip_bot {
            if st.hover.as_ref() == Some(&gid) {
                surf.fill_rect(gr.x, gr.y, gr.w, gr.h, pal.cp_menu_hover);
            }
            // Classic [+] / [-] box
            let bx = gr.x + px(10.0, scale);
            let bsz = px(11.0, scale);
            let by = gr.y + (gr.h - bsz) / 2;
            surf.stroke_rect(bx, by, bsz, bsz, t1, pal.cp_dim);
            surf.fill_rect(bx + px(2.0, scale), by + bsz / 2, bsz - px(4.0, scale), t1, pal.cp_text);
            if !expanded {
                surf.fill_rect(bx + bsz / 2, by + px(2.0, scale), t1, bsz - px(4.0, scale), pal.cp_text);
            }
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                bx + bsz + px(8.0, scale),
                gr.y + (gr.h + asc - desc) / 2,
                gr.x + gr.w - px(8.0, scale),
                g.title,
                12.0,
                scale,
                FontRole::UiBold,
                pal.cp_text,
            );
        }
        st.hits.push(HitZone {
            rect: gr,
            id: gid,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        ty += tree_row_h;

        if expanded {
            for item in &g.items {
                let iid = HitId::AdvPickSetting(item.key.to_string());
                let ir = Rect {
                    x: tree_rect.x + t1,
                    y: ty,
                    w: tree_rect.w - t1 * 2,
                    h: tree_row_h,
                };
                let selected = st.adv_selected.as_deref() == Some(item.key);
                if ir.y + ir.h >= clip_top && ir.y <= clip_bot {
                    if selected {
                        surf.fill_rect(ir.x, ir.y, ir.w, ir.h, pal.cp_menu_hover);
                    } else if item.editable && st.hover.as_ref() == Some(&iid) {
                        surf.fill_rect(ir.x, ir.y, ir.w, ir.h, pal.cp_menu_hover);
                    }
                    let lx = ir.x + px(36.0, scale);
                    let base = ir.y + (ir.h + asc - desc) / 2;
                    let prefix = format!("{}: ", item.label);
                    let pw = text.draw_line_bgra(
                        surf.pixels_mut(),
                        bw,
                        bh,
                        lx,
                        base,
                        ir.x + ir.w - px(100.0, scale),
                        &prefix,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        if item.editable {
                            pal.cp_text
                        } else {
                            pal.cp_dim
                        },
                    );
                    let vcol = if item.editable {
                        pal.cp_link
                    } else {
                        pal.cp_dim
                    };
                    text.draw_line_bgra(
                        surf.pixels_mut(),
                        bw,
                        bh,
                        lx + pw + px(2.0, scale),
                        base,
                        ir.x + ir.w - px(8.0, scale),
                        &item.value,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        vcol,
                    );
                }
                st.hits.push(HitZone {
                    rect: ir,
                    id: iid,
                    cursor: if item.editable {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                    enabled: item.editable,
                });
                ty += tree_row_h;
            }
        }
    }

    y += tree_h + px(14.0, scale);

    if let Some(ref err) = st.result_error {
        let (_, eh) = draw_wrapped(surf, text, x, y, w, err, 12.0, scale, FontRole::UiRegular, pal.cp_warn, false, clip_top, clip_bot);
        y += eh + px(10.0, scale);
    }

    // Bottom button row: [Restore plan defaults] ... [OK] [Cancel] [Apply]
    let btn_h = px(28.0, scale);
    let gap = px(8.0, scale);
    let rest_w = px(155.0, scale);
    let ok_w = px(78.0, scale);
    let cancel_w = px(78.0, scale);
    let apply_w = px(78.0, scale);

    draw_button(st, surf, text, Rect { x, y, w: rest_w, h: btn_h }, "Restore plan defaults", HitId::AdvRestoreDefaults, false, true, scale, clip_top, clip_bot);
    let apply_x = x + w - apply_w;
    let cancel_x = apply_x - gap - cancel_w;
    let ok_x = cancel_x - gap - ok_w;
    draw_button(st, surf, text, Rect { x: ok_x, y, w: ok_w, h: btn_h }, "OK", HitId::AdvOkBtn, true, true, scale, clip_top, clip_bot);
    draw_button(st, surf, text, Rect { x: cancel_x, y, w: cancel_w, h: btn_h }, "Cancel", HitId::AdvCancelBtn, false, true, scale, clip_top, clip_bot);
    draw_button(st, surf, text, Rect { x: apply_x, y, w: apply_w, h: btn_h }, "Apply", HitId::AdvApplyBtn, false, true, scale, clip_top, clip_bot);

    y + btn_h + px(8.0, scale)
}

fn render_save_row(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let mut cy = y + px(24.0, scale);
    if let Some(ref err) = st.result_error {
        let (_, eh) = draw_wrapped(surf, text, x, cy, w, err, 12.0, scale, FontRole::UiRegular, st.pal.cp_warn, false, clip_top, clip_bot);
        cy += eh + px(10.0, scale);
    }
    let btn_h = px(28.0, scale);
    let gap = px(8.0, scale);
    let cancel_w = px(88.0, scale);
    let save_w = px(104.0, scale);
    let cancel_x = x + w - cancel_w;
    let save_x = cancel_x - gap - save_w;

    draw_button(
        st,
        surf,
        text,
        Rect {
            x: save_x,
            y: cy,
            w: save_w,
            h: btn_h,
        },
        "Save changes",
        HitId::SaveBtn,
        true,
        true,
        scale,
        clip_top,
        clip_bot,
    );
    draw_button(
        st,
        surf,
        text,
        Rect {
            x: cancel_x,
            y: cy,
            w: cancel_w,
            h: btn_h,
        },
        "Cancel",
        HitId::CancelBtn,
        false,
        true,
        scale,
        clip_top,
        clip_bot,
    );
    cy + btn_h - y
}

fn method_label(m: &str) -> &'static str {
    if m == "brightness" {
        "Brightness to 0 (the local screen-off program; keeps the display link up, a key press turns it on)"
    } else {
        "Signal off (DPMS)"
    }
}

fn vendor_mode_label(m: &str) -> &'static str {
    match m {
        "normal" => "Normal",
        "silent" => "Low / Silent",
        "performance" => "High / Performance",
        "no-noise" => "No Noise",
        _ => "Auto (follow power plan)",
    }
}

// ------------------------------------------------------------------ Interactive window loop

fn window_root_origin(conn: &RustConnection, root: u32, win: u32) -> (i32, i32) {
    conn.translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0))
}

fn show_dropdown(
    conn: &RustConnection,
    screen_num: usize,
    root: u32,
    win: u32,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    anchor: Rect,
    items: &[MenuItem],
    scale: f32,
    light: bool,
    on_expose: &mut dyn FnMut(),
) -> Option<String> {
    let (ox, oy) = window_root_origin(conn, root, win);
    show_context_menu_with_expose(
        conn,
        screen_num,
        text,
        icons,
        items,
        ox + anchor.x,
        oy + anchor.y + anchor.h,
        scale,
        None,
        Some(light),
        Some(on_expose),
    )
}

const READ_ONLY_TEXT: &str =
    "Read-only: Power Options was opened from an automation session, so nothing was changed.";

fn time_menu_items(current: i64) -> Vec<MenuItem> {
    power::time_items(Some(current))
        .into_iter()
        .map(|(v, label)| {
            MenuItem::action(v.to_string(), label).with_mark(if v == current {
                MenuMark::Radio
            } else {
                MenuMark::None
            })
        })
        .collect()
}

fn action_menu_items(allowed: &[&str], current: &str) -> Vec<MenuItem> {
    allowed
        .iter()
        .copied()
        .filter(|a| power::possible(a))
        .map(|a| {
            MenuItem::action(a, action_text(a)).with_mark(if a == current {
                MenuMark::Radio
            } else {
                MenuMark::None
            })
        })
        .collect()
}

pub fn run_ui(opts: UiOpts) -> i32 {
    shm_surface::configure_glibc_allocator();

    let ui_sock = power::ui_socket_path();
    let _ui_lock = if !opts.standalone && opts.shot.is_none() {
        if ui_sock.exists()
            && matches!(
                ipc::ask(
                    &ui_sock,
                    &format!("PAGE {}", opts.page.as_str()),
                    Duration::from_secs(2),
                ),
                ipc::AskResult::Reply(_)
            )
        {
            return 0;
        }
        match InstanceLock::acquire_app(UI_APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                let r = ipc::ask(
                    &ui_sock,
                    &format!("PAGE {}", opts.page.as_str()),
                    Duration::from_secs(3),
                );
                return if matches!(r, ipc::AskResult::Reply(_)) {
                    0
                } else {
                    1
                };
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("nfua-power: cannot open X11 display");
        return 1;
    };
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let def_w = (940.0 * scale).round() as u32;
    let def_h = (640.0 * scale).round() as u32;
    let min_w = (600.0 * scale).round() as u32;
    let min_h = (420.0 * scale).round() as u32;

    let geom_store = WindowGeomStore::from_path(power::config_dir().join("windows.json"));
    let saved = if opts.shot.is_none() {
        geom_store.load("main", scale)
    } else {
        None
    };
    let screen = &conn.setup().roots[screen_num];
    let (init_x, init_y, init_w, init_h) = if let Some(g) = saved {
        window_geom::clamp_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, min_w, min_h)
    } else {
        let cx = ((screen.width_in_pixels as i32 - def_w as i32) / 2).max(0);
        let cy = ((screen.height_in_pixels as i32 - def_h as i32) / 2).max(0);
        window_geom::clamp_to_workarea(&conn, screen_num, cx, cy, def_w, def_h, min_w, min_h)
    };

    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        init_x,
        init_y,
        init_w,
        init_h,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) else {
        eprintln!("nfua-power: failed to create X11 window");
        return 1;
    };

    let mut st = AppState::new(&opts);
    window_geom::set_window_title(&conn, win.window, st.page.title());
    window_geom::set_wm_class(&conn, win.window, "nfua-power", "nfua-power");

    let mut icon_loader = IconLoader::new();
    icons::set_window_icon(&conn, win.window, &mut icon_loader);

    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("nfua-power: FreeType text engine unavailable");
            return 1;
        }
    };
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, init_w, init_h);

    // Pre-map paint (zero flash!)
    render_app(&mut st, &mut surf, &mut text, &mut icon_loader, scale);

    if let Some(ref shot_path) = opts.shot {
        if let Some(parent) = shot_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let rc = match surf.save_png(shot_path) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("nfua-power --shot failed: {e}");
                1
            }
        };
        surf.release(&conn);
        let _ = conn.destroy_window(win.window);
        let _ = conn.flush();
        return rc;
    }

    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);

    let mut server = if !opts.standalone {
        LineServer::bind(&ui_sock).ok().flatten()
    } else {
        None
    };

    let mut clipboard = ClipboardManager::new(&conn).ok();
    let keys = PhysicalKeys::from_connection(&conn);
    // Typed text follows the active layout (group bits), so Ukrainian letters reach the search box.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut tkeys = SearchKeys::from_connection(&conn);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut theme_cache = ThemeCache::new();
    // Shell theme / font changes arrive through inotify, so an idle window sleeps in poll(2)
    // with no timeout (0 wakeups) instead of stat-polling the files four times a second.
    let mut theme_watch =
        FileWatcher::new(&[shell_theme::theme_file(), shell_theme::fonts_file()]).ok();
    let mut theme_poll_due = theme_watch.is_none();
    // SIGTERM / SIGINT / SIGHUP leave the loop, so geometry is saved and the socket removed.
    let term = crate::daemon::TermSignals::install().ok();
    let mut running = true;
    // A menu-bar menu the user moved to with the pointer / arrow keys: reopened on the next
    // pass so the menu bar is repainted with the new title highlighted first.
    let mut pending_menu: Option<usize> = None;
    // A left-button release only counts as a click when its press also reached this window.
    // Popup menus pick their item on the press and close, so the matching release would land
    // here and click whatever lies under the picked item (e.g. collapse a tree group).
    let mut clicks = ClickTracker::default();

    while running {
        let mut dirty = false;
        let mut title_changed = false;

        // Check shell theme/font live updates
        if theme_poll_due && theme_cache.refresh() {
            text.reload_smoothing();
            st.pal = Palette::resolve(&st.theme_pin, st.theme_override);
            dirty = true;
        }

        // Handle UI IPC socket commands
        if let Some(ref mut srv) = server {
            srv.poll_once(|line, _pid| {
                if line == "PING" {
                    return None;
                }
                if line == "QUIT" {
                    running = false;
                    return Some("OK".into());
                }
                if line == "STATE" {
                    return Some(st.state_json().to_string());
                }
                if let Some(rest) = line.strip_prefix("PAGE") {
                    let arg = rest.trim();
                    if let Some(p) = Page::from_str(arg) {
                        st.navigate(p, true);
                        title_changed = true;
                        dirty = true;
                    }
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    return Some("OK".into());
                }
                Some("ERR unknown command".into())
            });
        }

        // Drain X11 events (coalesce MotionNotify to eliminate redundant repaints)
        let mut last_motion: Option<(i32, i32)> = None;
        let mut pending_click: Option<(i32, i32)> = None;
        // Hit zones move under a still pointer after a scroll, a click or a closed popup.
        let mut rehover = false;

        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => {
                    // X server gone: poll(2) would report POLLHUP at once forever (a busy spin).
                    eprintln!("nfua-power: X connection lost: {e}");
                    running = false;
                    break;
                }
            };
            match ev {
                Event::Expose(_) => dirty = true,
                Event::ConfigureNotify(cfg) => {
                    let nw = (cfg.width as u32).max(1);
                    let nh = (cfg.height as u32).max(1);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        running = false;
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref cb) = clipboard {
                        cb.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(ev) => {
                    if let Some(ref mut cb) = clipboard {
                        cb.handle_selection_clear(&ev);
                    }
                }
                Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                    tkeys = SearchKeys::from_connection(&conn);
                }
                Event::Unknown(ref raw)
                    if xkb_event.is_some_and(|code| xkb::is_xkb_keymap_change(raw, code)) =>
                {
                    tkeys = SearchKeys::from_connection(&conn);
                }
                Event::LeaveNotify(_) => {
                    let mut changed = false;
                    if st.hover.is_some() {
                        st.hover = None;
                        cursors.set(&conn, win.window, CursorKind::Arrow);
                        changed = true;
                    }
                    if st.sb_drag.is_none() && st.sb_hover {
                        st.sb_hover = false;
                        changed = true;
                    }
                    if changed {
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) => {
                    let mx = m.event_x as i32;
                    let my = m.event_y as i32;
                    if let (Some(grab), Some(sb)) = (st.sb_drag, st.body_sb) {
                        let ns = sb.drag_scroll(my, grab);
                        if ns != st.scroll_y {
                            st.scroll_y = ns;
                            dirty = true;
                        }
                    } else {
                        last_motion = Some((mx, my));
                    }
                }
                Event::ButtonPress(bp) => {
                    if bp.detail == 1 {
                        clicks.press();
                        if let Some(sb) = st.body_sb {
                            if let Some((grab, jump)) =
                                sb.on_press(bp.event_x as i32, bp.event_y as i32)
                            {
                                st.sb_drag = Some(grab);
                                st.sb_hover = true;
                                if let Some(ns) = jump {
                                    st.scroll_y = ns;
                                }
                                dirty = true;
                            }
                        }
                    } else if bp.detail == 4 || bp.detail == 5 {
                        let step = px(48.0, scale);
                        let max_s = (st.content_h - st.viewport_h).max(0);
                        if bp.detail == 4 {
                            st.scroll_y = (st.scroll_y - step).max(0);
                        } else {
                            st.scroll_y = (st.scroll_y + step).min(max_s);
                        }
                        dirty = true;
                        rehover = true;
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    let is_click = clicks.release();
                    if st.sb_drag.take().is_some() {
                        let mx = br.event_x as i32;
                        let my = br.event_y as i32;
                        st.sb_hover = st.body_sb.is_some_and(|sb| sb.hit_track(mx, my));
                        dirty = true;
                    } else if is_click {
                        pending_click = Some((br.event_x as i32, br.event_y as i32));
                    }
                }
                Event::KeyPress(kp) => {
                    let alt = kp.state.contains(KeyButMask::MOD1);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    if keys.is_keycode(kp.detail, 0xffc2) {
                        // F5
                        st.refresh();
                        dirty = true;
                    } else if alt && keys.is_keycode(kp.detail, shm_surface::XK_LEFT) {
                        st.go_back();
                        title_changed = true;
                        dirty = true;
                    } else if alt && keys.is_keycode(kp.detail, shm_surface::XK_RIGHT) {
                        st.go_forward();
                        title_changed = true;
                        dirty = true;
                    } else if ctrl && keys.is_keycode(kp.detail, b'c' as u32) {
                        if let Some(ref mut cb) = clipboard {
                            cb.set_text(&conn, win.window, st.address_string());
                        }
                    } else if keys.is_keycode(kp.detail, shm_surface::XK_ESCAPE) {
                        if st.search_focused {
                            st.search_focused = false;
                            dirty = true;
                        } else if st.page != Page::Plans {
                            st.navigate(Page::Plans, true);
                            title_changed = true;
                            dirty = true;
                        }
                    } else if st.search_focused {
                        if keys.is_keycode(kp.detail, shm_surface::XK_RETURN) {
                            st.launch_cmd(&["nfua-settings", "--control", "all"]);
                        } else if keys.is_keycode(kp.detail, 0xff08) {
                            // Backspace
                            st.search_text.pop();
                            dirty = true;
                        } else if let Some(ch) = search_char(&tkeys, kp.detail, u16::from(kp.state)) {
                            if push_search_char(&mut st.search_text, ch) {
                                dirty = true;
                            }
                        }
                    } else if keys.is_keycode(kp.detail, 0xff08) {
                        // Backspace outside search -> Up
                        st.go_up();
                        title_changed = true;
                        dirty = true;
                    }
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = last_motion {
            let next_sb_hover = st.body_sb.is_some_and(|sb| sb.hit_track(mx, my));
            if next_sb_hover != st.sb_hover {
                st.sb_hover = next_sb_hover;
                dirty = true;
            }
            let (next_hover, next_cursor) = if next_sb_hover {
                (None, CursorKind::Arrow)
            } else {
                hover_at(&st.hits, mx, my)
            };
            cursors.set(&conn, win.window, next_cursor);
            if next_hover != st.hover {
                st.hover = next_hover;
                dirty = true;
            }
        }

        let menu_hit = pending_menu
            .take()
            .and_then(|idx| st.hits.iter().find(|h| h.id == HitId::Menu(idx)).cloned());
        if menu_hit.is_some() || pending_click.is_some() {
            let hit = menu_hit.or_else(|| {
                let (cx, cy) = pending_click?;
                st.hits.iter().rev().find(|h| h.rect.contains(cx, cy)).cloned()
            });
            rehover = true;
            if let Some(HitId::Menu(idx)) = hit.as_ref().filter(|h| h.enabled).map(|h| &h.id) {
                // Show the opened menu's title highlighted while its popup is up.
                st.hover = Some(HitId::Menu(*idx));
                render_app(&mut st, &mut surf, &mut text, &mut icon_loader, scale);
                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                dirty = true;
            }
            let was_search = st.search_focused;
            st.search_focused = matches!(hit.as_ref().map(|h| &h.id), Some(HitId::Search));
            if was_search != st.search_focused {
                dirty = true;
            }

            if let Some(hz) = hit {
                if hz.enabled {
                    let mut present_host = || {
                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                    };
                    match hz.id {
                        HitId::Back => {
                            st.go_back();
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::Forward => {
                            st.go_forward();
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::Up => {
                            st.go_up();
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::Refresh => {
                            st.refresh();
                            dirty = true;
                        }
                        HitId::Recent => {
                            let items: Vec<MenuItem> = st
                                .history
                                .iter()
                                .rev()
                                .take(10)
                                .enumerate()
                                .map(|(i, p)| MenuItem::action(format!("{i}:{}", p.as_str()), p.title()))
                                .collect();
                            if let Some(picked) = show_dropdown(
                                &conn,
                                screen_num,
                                win.root,
                                win.window,
                                &mut text,
                                &mut icon_loader,
                                hz.rect,
                                &items,
                                scale,
                                st.pal.light,
                                &mut present_host,
                            ) {
                                if let Some((_, pstr)) = picked.split_once(':') {
                                    if let Some(p) = Page::from_str(pstr) {
                                        st.navigate(p, true);
                                        title_changed = true;
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        HitId::Crumb(idx) => {
                            if let Some((_, target)) = st.crumb_targets.get(idx).cloned() {
                                match target {
                                    CrumbTarget::Page(p) => {
                                        st.navigate(p, true);
                                        title_changed = true;
                                        dirty = true;
                                    }
                                    CrumbTarget::Cmd(argv) => {
                                        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
                                        st.launch_cmd(&refs);
                                    }
                                }
                            }
                        }
                        HitId::Menu(menu_idx) => {
                            let (ox, oy) = window_root_origin(&conn, win.root, win.window);
                            let root_rects: Vec<(i32, i32, i32, i32)> = st
                                .menubar_rects
                                .iter()
                                .map(|r| (ox + r.x, oy + r.y, r.w, r.h))
                                .collect();
                            let items = build_menubar_items(menu_idx, &st.theme_pin);
                            if let Some(&(rx, ry, _, rh)) = root_rects.get(menu_idx) {
                                match show_menubar_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icon_loader,
                                    &items,
                                    rx,
                                    ry + rh,
                                    scale,
                                    None,
                                    Some(st.pal.light),
                                    Some(&mut present_host),
                                    &root_rects,
                                    menu_idx,
                                ) {
                                    MenuOutcome::SwitchMenu(next_idx) => {
                                        // Reopen on the next pass, after the menu bar shows
                                        // the new title highlighted.
                                        pending_menu = Some(next_idx);
                                    }
                                    MenuOutcome::Picked(action) => {
                                        match action.as_str() {
                                            "close" => running = false,
                                            "copy_addr" => {
                                                if let Some(ref mut cb) = clipboard {
                                                    cb.set_text(&conn, win.window, st.address_string());
                                                }
                                            }
                                            "refresh" => {
                                                st.refresh();
                                                dirty = true;
                                            }
                                            "theme_follow" => {
                                                st.set_theme("follow");
                                                dirty = true;
                                            }
                                            "theme_dark" => {
                                                st.set_theme("dark");
                                                dirty = true;
                                            }
                                            "theme_light" => {
                                                st.set_theme("light");
                                                dirty = true;
                                            }
                                            "cp_home" => {
                                                st.launch_cmd(&["nfua-settings", "--control", "home"]);
                                            }
                                            "shortcuts" => {
                                                dialogs::show_shortcuts_dialog(
                                                    &conn,
                                                    screen_num,
                                                    win.window,
                                                    &mut text,
                                                    scale,
                                                    st.pal.light,
                                                    "Power Options — Keyboard Shortcuts",
                                                    &[(
                                                        "Navigation",
                                                        &[
                                                            ("Alt+Left", "Back"),
                                                            ("Alt+Right", "Forward"),
                                                            ("Backspace", "Up one level"),
                                                            ("F5", "Refresh power plans & status"),
                                                            ("Ctrl+C", "Copy Control Panel address"),
                                                            ("Esc", "Return to Power Options"),
                                                        ],
                                                    )],
                                                    &mut present_host,
                                                );
                                                dirty = true;
                                            }
                                            "about" => {
                                                dialogs::show_about_dialog(
                                                    &conn,
                                                    screen_num,
                                                    win.window,
                                                    &mut text,
                                                    scale,
                                                    st.pal.light,
                                                    &AboutInfo {
                                                        app_name: "Power Options",
                                                        version: env!("CARGO_PKG_VERSION"),
                                                        summary: "Control Panel Power Options and native logind power-button handler for NFUA OS.",
                                                        bullets: &[
                                                            "Manages power plans, per-plan display & sleep timeouts, and wakeup password protection.",
                                                            "Holds logind key/lid block inhibitors with zero-poll XInput2 + XSync handling.",
                                                            "Supports desktop & laptop AC/Battery profiles, Battery saver, and 3-tier cooling.",
                                                        ],
                                                        shortcuts: &[
                                                            ("Alt+Left / Alt+Right", "Navigate history"),
                                                            ("F5", "Refresh"),
                                                            ("Esc", "Return to Power Options"),
                                                        ],
                                                        footer: "NFUA OS",
                                                    },
                                                    &mut present_host,
                                                );
                                                dirty = true;
                                            }
                                            _ => {}
                                        }
                                    }
                                    MenuOutcome::Closed => {}
                                }
                            }
                        }
                        HitId::SideHome => st.launch_cmd(&["nfua-settings", "--control", "home"]),
                        HitId::SideButtons | HitId::SideLid => {
                            st.navigate(Page::Buttons, true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::SideDisplay | HitId::SideSleep => {
                            st.editing_plan = None;
                            st.navigate(Page::Edit, true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::SideSound => st.launch_cmd(&["nfua-sound"]),
                        HitId::PlanRadio(name) => {
                            st.choose_plan(&name);
                            dirty = true;
                        }
                        HitId::PlanEdit(name) => {
                            st.editing_plan = Some(name);
                            st.navigate(Page::Edit, true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::FanBoostCheck if st.refuse_write() => dirty = true,
                        HitId::FanBoostCheck => {
                            let fb_mode = st
                                .settings
                                .get("fan_boost")
                                .and_then(Value::as_str)
                                .unwrap_or("auto");
                            let cur = fb_mode == "on" || (fb_mode != "off" && st.cooling.fan_boost_active);
                            let next = !cur;
                            let mut vals = Map::new();
                            vals.insert("fan_boost".into(), json!(if next { "on" } else { "off" }));
                            let (ok, text_res) = power::send_settings(&vals);
                            if ok && text_res.contains("not running") && !cooling::in_automation() {
                                cooling::set_hwmon_fan_boost(next, None);
                            }
                            st.refresh();
                            dirty = true;
                        }
                        HitId::VendorFanCombo if st.refuse_write() => dirty = true,
                        HitId::VendorFanCombo => {
                            let cur = st
                                .settings
                                .get("vendor_fan_mode")
                                .and_then(Value::as_str)
                                .unwrap_or("auto");
                            let items: Vec<MenuItem> = [
                                ("auto", "Auto (follow power plan)"),
                                ("normal", "Normal"),
                                ("silent", "Low / Silent"),
                                ("performance", "High / Performance"),
                                ("no-noise", "No Noise"),
                            ]
                            .iter()
                            .map(|(k, l)| {
                                MenuItem::action(*k, *l).with_mark(if *k == cur {
                                    MenuMark::Radio
                                } else {
                                    MenuMark::None
                                })
                            })
                            .collect();
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                let mut vals = Map::new();
                                vals.insert("vendor_fan_mode".into(), json!(p));
                                let _ = power::send_settings(&vals);
                                st.refresh();
                                dirty = true;
                            }
                        }
                        HitId::EditDisplayCombo => {
                            let items = time_menu_items(st.edit_draft.display_off);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.edit_draft.display_off = v;
                                    dirty = true;
                                }
                            }
                        }
                        HitId::EditSleepCombo => {
                            let items = time_menu_items(st.edit_draft.sleep_after);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.edit_draft.sleep_after = v;
                                    dirty = true;
                                }
                            }
                        }
                        HitId::EditDisplayBatteryCombo => {
                            let items = time_menu_items(st.edit_draft.display_off_battery);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.edit_draft.display_off_battery = v;
                                    dirty = true;
                                }
                            }
                        }
                        HitId::EditSleepBatteryCombo => {
                            let items = time_menu_items(st.edit_draft.sleep_after_battery);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.edit_draft.sleep_after_battery = v;
                                    dirty = true;
                                }
                            }
                        }
                        HitId::EditMethodCombo => {
                            let items = vec![
                                MenuItem::action("dpms", method_label("dpms")).with_mark(
                                    if st.edit_draft.display_method == "dpms" {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                                MenuItem::action("brightness", method_label("brightness")).with_mark(
                                    if st.edit_draft.display_method == "brightness" {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                            ];
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.edit_draft.display_method = p;
                                dirty = true;
                            }
                        }
                        HitId::EditSaverCombo => {
                            let mut levels: Vec<i64> = SAVER_LEVELS.iter().copied().filter(|&v| v > 0).collect();
                            if st.edit_draft.saver_threshold > 0 && !levels.contains(&st.edit_draft.saver_threshold) {
                                levels.push(st.edit_draft.saver_threshold);
                                levels.sort_unstable();
                            }
                            levels.push(0);
                            let items: Vec<MenuItem> = levels
                                .into_iter()
                                .map(|v| {
                                    let lbl = if v == 0 {
                                        "Never".to_string()
                                    } else {
                                        format!("{v}%")
                                    };
                                    MenuItem::action(v.to_string(), lbl).with_mark(
                                        if v == st.edit_draft.saver_threshold {
                                            MenuMark::Radio
                                        } else {
                                            MenuMark::None
                                        },
                                    )
                                })
                                .collect();
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.edit_draft.saver_threshold = v;
                                    dirty = true;
                                }
                            }
                        }
                        HitId::EditAutoProfileCheck => {
                            st.edit_draft.ac_battery_auto_profile = !st.edit_draft.ac_battery_auto_profile;
                            dirty = true;
                        }
                        HitId::EditRestoreDefaults => {
                            st.restore_edit_defaults();
                            dirty = true;
                        }
                        HitId::EditOpenAdvanced => {
                            st.navigate(Page::Advanced, true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::BtnPowerCombo => {
                            let items = action_menu_items(ACTIONS, &st.buttons_draft.button);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.button = p;
                                dirty = true;
                            }
                        }
                        HitId::BtnSleepCombo => {
                            let items = action_menu_items(ACTIONS, &st.buttons_draft.sleep_button);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.sleep_button = p;
                                dirty = true;
                            }
                        }
                        HitId::BtnPowerBatteryCombo => {
                            let items = action_menu_items(ACTIONS, &st.buttons_draft.button_battery);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.button_battery = p;
                                dirty = true;
                            }
                        }
                        HitId::BtnSleepBatteryCombo => {
                            let items = action_menu_items(ACTIONS, &st.buttons_draft.sleep_button_battery);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.sleep_button_battery = p;
                                dirty = true;
                            }
                        }
                        HitId::BtnLidCombo => {
                            let items = action_menu_items(LID_ACTIONS, &st.buttons_draft.lid);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.lid = p;
                                dirty = true;
                            }
                        }
                        HitId::BtnLidBatteryCombo => {
                            let items = action_menu_items(LID_ACTIONS, &st.buttons_draft.lid_battery);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.lid_battery = p;
                                dirty = true;
                            }
                        }
                        HitId::PwRadio(v) => {
                            st.buttons_draft.wakeup_password = v;
                            dirty = true;
                        }
                        HitId::SaveBtn => {
                            match st.page {
                                Page::Edit => st.save_edit(true),
                                Page::Buttons => st.save_buttons(),
                                _ => {}
                            }
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::CancelBtn | HitId::AdvCancelBtn => {
                            st.navigate(Page::Plans, true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::AdvPlanCombo => {
                            let items: Vec<MenuItem> = PLANS
                                .iter()
                                .map(|&p| {
                                    let suf = if st.plans.active.as_deref() == Some(p) {
                                        " [Active]"
                                    } else {
                                        ""
                                    };
                                    MenuItem::action(p, format!("{}{suf}", plan_text(p))).with_mark(
                                        if p == st.adv_plan {
                                            MenuMark::Radio
                                        } else {
                                            MenuMark::None
                                        },
                                    )
                                })
                                .collect();
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.editing_plan = Some(p);
                                st.reload_drafts();
                                dirty = true;
                            }
                        }
                        HitId::AdvToggleGroup(gid) => {
                            if st.adv_expanded.contains(&gid) {
                                st.adv_expanded.remove(&gid);
                            } else {
                                st.adv_expanded.insert(gid);
                            }
                            dirty = true;
                        }
                        HitId::AdvPickSetting(key) => {
                            st.adv_selected = Some(key.clone());
                            let anchor = Rect {
                                x: hz.rect.x + px(220.0, scale),
                                y: hz.rect.y,
                                w: px(160.0, scale),
                                h: hz.rect.h,
                            };
                            match key.as_str() {
                                "display_off" => {
                                    let items = time_menu_items(st.edit_draft.display_off);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.display_off = v;
                                        }
                                    }
                                }
                                "display_off_battery" => {
                                    let items = time_menu_items(st.edit_draft.display_off_battery);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.display_off_battery = v;
                                        }
                                    }
                                }
                                "sleep_after" => {
                                    let items = time_menu_items(st.edit_draft.sleep_after);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.sleep_after = v;
                                        }
                                    }
                                }
                                "sleep_after_battery" => {
                                    let items = time_menu_items(st.edit_draft.sleep_after_battery);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.sleep_after_battery = v;
                                        }
                                    }
                                }
                                "wakeup_password" => {
                                    st.buttons_draft.wakeup_password = !st.buttons_draft.wakeup_password;
                                }
                                "lock_on_idle" => {
                                    st.edit_draft.lock_on_idle = !st.edit_draft.lock_on_idle;
                                }
                                "hdd_spindown" => {
                                    let items = time_menu_items(st.edit_draft.hdd_spindown);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.hdd_spindown = v;
                                        }
                                    }
                                }
                                "button" => {
                                    let items = action_menu_items(ACTIONS, &st.buttons_draft.button);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        st.buttons_draft.button = p;
                                    }
                                }
                                "sleep_button" => {
                                    let items = action_menu_items(ACTIONS, &st.buttons_draft.sleep_button);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        st.buttons_draft.sleep_button = p;
                                    }
                                }
                                "lid" => {
                                    let items = action_menu_items(LID_ACTIONS, &st.buttons_draft.lid);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        st.buttons_draft.lid = p;
                                    }
                                }
                                "lid_battery" => {
                                    let items = action_menu_items(LID_ACTIONS, &st.buttons_draft.lid_battery);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        st.buttons_draft.lid_battery = p;
                                    }
                                }
                                "ac_battery_auto_profile" => {
                                    st.edit_draft.ac_battery_auto_profile = !st.edit_draft.ac_battery_auto_profile;
                                }
                                "display_method" => {
                                    let items = vec![
                                        MenuItem::action("dpms", "Signal off (DPMS)").with_mark(
                                            if st.edit_draft.display_method == "dpms" {
                                                MenuMark::Radio
                                            } else {
                                                MenuMark::None
                                            },
                                        ),
                                        MenuItem::action("brightness", "Brightness to 0").with_mark(
                                            if st.edit_draft.display_method == "brightness" {
                                                MenuMark::Radio
                                            } else {
                                                MenuMark::None
                                            },
                                        ),
                                    ];
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        st.edit_draft.display_method = p;
                                    }
                                }
                                "saver_threshold" => {
                                    let mut levels: Vec<i64> = SAVER_LEVELS.iter().copied().filter(|&v| v > 0).collect();
                                    levels.push(0);
                                    let items: Vec<MenuItem> = levels
                                        .into_iter()
                                        .map(|v| {
                                            let lbl = if v == 0 { "Never".to_string() } else { format!("{v}%") };
                                            MenuItem::action(v.to_string(), lbl).with_mark(
                                                if v == st.edit_draft.saver_threshold {
                                                    MenuMark::Radio
                                                } else {
                                                    MenuMark::None
                                                },
                                            )
                                        })
                                        .collect();
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.saver_threshold = v;
                                        }
                                    }
                                }
                                "cooling_profile" => {
                                    let cur = st.cooling.platform_profile.current.as_deref().unwrap_or("");
                                    let items: Vec<MenuItem> = st
                                        .cooling
                                        .platform_profile
                                        .choices
                                        .iter()
                                        .map(|c| {
                                            MenuItem::action(c, c).with_mark(if c == cur {
                                                MenuMark::Radio
                                            } else {
                                                MenuMark::None
                                            })
                                        })
                                        .collect();
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host)
                                        .filter(|_| !st.refuse_write())
                                    {
                                        let (ok, err) = cooling::set_platform_profile(&p, None);
                                        if !ok {
                                            st.result_error = Some(err);
                                        } else {
                                            st.cooling = power::cooling_state(Some(!cooling::in_automation()));
                                        }
                                    }
                                }
                                "fan_boost" => {
                                    let cur = st.settings.get("fan_boost").and_then(Value::as_str).unwrap_or("auto");
                                    let items: Vec<MenuItem> = ["auto", "on", "off"]
                                        .iter()
                                        .map(|&v| {
                                            MenuItem::action(v, v).with_mark(if v == cur {
                                                MenuMark::Radio
                                            } else {
                                                MenuMark::None
                                            })
                                        })
                                        .collect();
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host)
                                        .filter(|_| !st.refuse_write())
                                    {
                                        let mut vals = Map::new();
                                        vals.insert("fan_boost".into(), json!(p));
                                        let _ = power::send_settings(&vals);
                                        st.refresh();
                                    }
                                }
                                _ => {}
                            }
                            dirty = true;
                        }
                        HitId::AdvRestoreDefaults => {
                            st.restore_edit_defaults();
                            dirty = true;
                        }
                        HitId::AdvApplyBtn => {
                            st.save_advanced(false);
                            dirty = true;
                        }
                        HitId::AdvOkBtn => {
                            st.save_advanced(true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::Search => {}
                    }
                }
            }
        }

        if title_changed {
            window_geom::set_window_title(&conn, win.window, st.page.title());
        }

        if dirty {
            render_app(&mut st, &mut surf, &mut text, &mut icon_loader, scale);
            if rehover && pending_menu.is_none() && st.sb_drag.is_none() {
                let ptr = conn
                    .query_pointer(win.window)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .filter(|r| r.same_screen);
                let (next_hover, next_cursor) = match ptr {
                    Some(r) => hover_at(&st.hits, i32::from(r.win_x), i32::from(r.win_y)),
                    None => (None, CursorKind::Arrow),
                };
                cursors.set(&conn, win.window, next_cursor);
                if next_hover != st.hover {
                    st.hover = next_hover;
                    render_app(&mut st, &mut surf, &mut text, &mut icon_loader, scale);
                }
            }
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
        }

        if !running {
            break;
        }

        // Poll X11 fd + optional UI socket fd
        let mut pfds = vec![libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(ref srv) = server {
            pfds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        let watch_idx = theme_watch.as_ref().map(|w| {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            pfds.len() - 1
        });
        let term_idx = term.as_ref().map(|t| {
            pfds.push(libc::pollfd {
                fd: t.read_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            pfds.len() - 1
        });
        let wait_ms = ui_poll_timeout(pending_menu.is_some(), theme_watch.is_some());
        // SAFETY: Valid pollfd array.
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait_ms);
        }
        if let Some(i) = term_idx {
            if pfds[i].revents & libc::POLLIN != 0 {
                if let Some(ref t) = term {
                    t.drain();
                }
            }
        }
        if crate::daemon::TermSignals::requested() {
            running = false;
        }
        theme_poll_due = theme_watch.is_none();
        if let (Some(i), Some(w)) = (watch_idx, theme_watch.as_mut()) {
            if pfds[i].revents & libc::POLLIN != 0 && !w.drain_changes().is_empty() {
                theme_poll_due = true;
            }
        }
        if !running {
            break;
        }
    }

    // Persist outer geometry before tearing down
    if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window) {
        let max = window_geom::is_maximized(&conn, win.window);
        let _ = geom_store.save("main", SavedGeom::new(ox, oy, ow, oh, max, scale));
    }
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    if let Some(srv) = server {
        drop(srv);
        let _ = std::fs::remove_file(&ui_sock);
    }
    drop(term);
    0
}

/// poll(2) timeout of the window loop: a pending menu-bar switch runs at once; otherwise the
/// window sleeps until X11, its socket, a signal or the theme watcher wakes it. Without an
/// inotify watcher it falls back to checking the theme files every 250 ms.
fn ui_poll_timeout(pending_menu: bool, theme_watched: bool) -> i32 {
    if pending_menu {
        0
    } else if theme_watched {
        -1
    } else {
        250
    }
}

fn build_menubar_items(menu_idx: usize, theme_pin: &str) -> Vec<MenuItem> {
    match menu_idx {
        0 => vec![MenuItem::action("close", "Close").with_shortcut("Alt+F4")],
        1 => vec![MenuItem::action("copy_addr", "Copy address").with_shortcut("Ctrl+C")],
        2 => vec![
            MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
            MenuItem::Separator,
            MenuItem::submenu(
                "Theme",
                vec![
                    MenuItem::action("theme_follow", "Follow the shell").with_mark(
                        if theme_pin == "follow" {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    ),
                    MenuItem::action("theme_dark", "Dark").with_mark(if theme_pin == "dark" {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    }),
                    MenuItem::action("theme_light", "Light").with_mark(if theme_pin == "light" {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    }),
                ],
            ),
        ],
        _ => vec![
            MenuItem::action("cp_home", "Control Panel"),
            MenuItem::Separator,
            MenuItem::action("shortcuts", "Keyboard Shortcuts"),
            MenuItem::action("about", "About Power Options"),
        ],
    }
}

fn plan_is_active(active: Option<&str>, plan: &str) -> bool {
    active.unwrap_or("balanced") == plan
}

/// Global (not per-plan) settings written by Advanced settings' OK / Apply. Hard disk spindown
/// and idle lock follow the ACTIVE plan, so a non-active plan picked in the combo must not
/// overwrite them (they are set from its defaults when that plan is chosen).
fn advanced_global_values(
    buttons: &ButtonsDraft,
    edit: &EditDraft,
    plan_active: bool,
    laptop: bool,
) -> Map<String, Value> {
    let mut vals = Map::new();
    vals.insert("button".into(), json!(buttons.button));
    vals.insert("sleep_button".into(), json!(buttons.sleep_button));
    vals.insert("wakeup_password".into(), json!(buttons.wakeup_password));
    if plan_active {
        vals.insert("hdd_spindown".into(), json!(edit.hdd_spindown));
        vals.insert("lock_on_idle".into(), json!(edit.lock_on_idle));
    }
    if laptop {
        vals.insert("lid".into(), json!(buttons.lid));
        vals.insert("lid_battery".into(), json!(buttons.lid_battery));
    }
    vals
}

/// Pairs left-button presses and releases seen by the main window.
#[derive(Debug, Default)]
struct ClickTracker {
    armed: bool,
}

impl ClickTracker {
    fn press(&mut self) {
        self.armed = true;
    }

    /// True when this release completes a press this window saw.
    fn release(&mut self) -> bool {
        std::mem::take(&mut self.armed)
    }
}

/// Hover target and cursor for a pointer at (`mx`, `my`): the topmost hit zone wins; disabled
/// zones keep their cursor but never highlight.
fn hover_at(hits: &[HitZone], mx: i32, my: i32) -> (Option<HitId>, CursorKind) {
    let hit = hits.iter().rev().find(|h| h.rect.contains(mx, my));
    (
        hit.filter(|h| h.enabled).map(|h| h.id.clone()),
        hit.map(|h| h.cursor).unwrap_or(CursorKind::Arrow),
    )
}

/// Printable character typed with `keycode` under `state`, in the active layout. Ctrl / Alt
/// chords are shortcuts, never text.
fn search_char(tkeys: &SearchKeys, keycode: u8, state: u16) -> Option<char> {
    // Control (bit 2) or Mod1 / Alt (bit 3).
    if state & (0x4 | 0x8) != 0 {
        return None;
    }
    xkb::keysym_to_char(tkeys.map.lookup_with_level3(keycode, state, tkeys.level3))
        .filter(|c| !c.is_control())
}

/// The shared layout-aware keymap (`nfua_common_rs::xkb`) plus the live AltGr modifier.
struct SearchKeys {
    map: xkb::CoreKeymap,
    level3: u16,
}

impl SearchKeys {
    fn from_connection(conn: &RustConnection) -> Self {
        let map = xkb::CoreKeymap::from_connection(conn);
        let level3 = xkb::level3_mask(conn, &map);
        Self { map, level3 }
    }
}

const SEARCH_MAX_CHARS: usize = 64;

/// Append one typed character, counting characters (not UTF-8 bytes, which cut Cyrillic text
/// to half the length).
fn push_search_char(text: &mut String, ch: char) -> bool {
    if text.chars().count() >= SEARCH_MAX_CHARS {
        return false;
    }
    text.push(ch);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drafts(plan: &str) -> (ButtonsDraft, EditDraft) {
        (
            ButtonsDraft {
                button: "ask".into(),
                sleep_button: "nothing".into(),
                button_battery: "ask".into(),
                sleep_button_battery: "nothing".into(),
                lid: "sleep".into(),
                lid_battery: "sleep".into(),
                wakeup_password: true,
            },
            EditDraft {
                plan: plan.into(),
                display_off: 10,
                sleep_after: 30,
                display_off_battery: 5,
                sleep_after_battery: 15,
                display_method: "dpms".into(),
                saver_threshold: 20,
                ac_battery_auto_profile: false,
                hdd_spindown: 20,
                lock_on_idle: true,
            },
        )
    }

    #[test]
    fn advanced_apply_on_inactive_plan_keeps_global_disk_and_lock() {
        // Regression: Power saver active (spindown 10), Advanced settings showing Balanced,
        // Apply wrote Balanced's spindown 20 over the active plan's value.
        assert!(!plan_is_active(Some("power-saver"), "balanced"));
        assert!(plan_is_active(None, "balanced"));
        let (b, e) = drafts("balanced");
        let vals = advanced_global_values(&b, &e, false, false);
        assert!(vals.get("hdd_spindown").is_none());
        assert!(vals.get("lock_on_idle").is_none());
        assert_eq!(vals["button"], json!("ask"));
        assert!(vals.get("lid").is_none());

        let vals = advanced_global_values(&b, &e, true, true);
        assert_eq!(vals["hdd_spindown"], json!(20));
        assert_eq!(vals["lock_on_idle"], json!(true));
        assert_eq!(vals["lid_battery"], json!("sleep"));
    }

    #[test]
    fn advanced_apply_keeps_every_edit_from_one_snapshot() {
        // Regression: Apply / OK saved the timeouts first, which refreshed and reloaded the
        // drafts from disk, so a new hard disk time (and button / password / lid edits) was lost.
        let mut st = AppState::offline(&UiOpts::default());
        st.plans.active = Some("power-saver".into());
        st.edit_draft.plan = "power-saver".into();
        st.edit_draft.hdd_spindown = 45;
        st.edit_draft.display_off = 7;
        st.edit_draft.lock_on_idle = false;
        st.buttons_draft.button = "shutdown".into();
        st.buttons_draft.wakeup_password = false;
        let (timeouts, _other, globals) = st.advanced_payload();
        assert_eq!(timeouts["display_off"], json!(7));
        assert_eq!(globals["hdd_spindown"], json!(45));
        assert_eq!(globals["lock_on_idle"], json!(false));
        assert_eq!(globals["button"], json!("shutdown"));
        assert_eq!(globals["wakeup_password"], json!(false));

        // Same edits on a plan that is not active: its timeouts are saved, the global disk /
        // lock values of the active plan are left alone.
        st.edit_draft.plan = "balanced".into();
        let (timeouts, _other, globals) = st.advanced_payload();
        assert_eq!(timeouts["display_off"], json!(7));
        assert!(globals.get("hdd_spindown").is_none());
        assert_eq!(globals["button"], json!("shutdown"));
    }

    #[test]
    fn read_only_session_refuses_every_save() {
        let mut st = AppState::offline(&UiOpts::default());
        st.read_only = true;
        assert!(st.refuse_write());
        assert_eq!(st.result_error.as_deref(), Some(READ_ONLY_TEXT));
        st.read_only = false;
        st.result_error = None;
        assert!(!st.refuse_write());
        assert!(st.result_error.is_none());
    }

    fn zone(x: i32, id: HitId, enabled: bool) -> HitZone {
        HitZone {
            rect: Rect { x, y: 0, w: 10, h: 10 },
            id,
            cursor: CursorKind::Pointer,
            enabled,
        }
    }

    #[test]
    fn popup_release_never_clicks_the_window_below() {
        // Regression: picking "Balanced" in the Advanced plan combo also collapsed the
        // "Hard disk" group under the picked item, because the popup consumed the press and
        // the release reached the main window.
        let mut c = ClickTracker::default();
        assert!(!c.release(), "release after a popup pick (press went to the popup)");
        c.press();
        assert!(c.release());
        assert!(!c.release(), "one press gives one click");
    }

    #[test]
    fn hover_at_picks_topmost_enabled_zone() {
        let hits = vec![
            zone(0, HitId::Menu(0), true),
            zone(20, HitId::Menu(2), false),
            zone(0, HitId::Menu(1), true), // drawn later = on top
        ];
        assert_eq!(hover_at(&hits, 5, 5), (Some(HitId::Menu(1)), CursorKind::Pointer));
        assert_eq!(hover_at(&hits, 25, 5), (None, CursorKind::Pointer));
        assert_eq!(hover_at(&hits, 50, 5), (None, CursorKind::Arrow));
    }

    #[test]
    fn search_box_takes_ukrainian_letters() {
        // Regression: the search box only accepted ASCII keysyms of the first layout, so
        // Ukrainian typing produced nothing (single `ua` layout) or Latin letters (`us,ua`).
        let km = SearchKeys {
            map: xkb::CoreKeymap::from_parts(
                10,
                4,
                vec![
                    0x0071, 0x0051, 0x06ca, 0x06ea, // q Q й Й
                    0x0073, 0x0053, 0x06a6, 0x06b6, // s S і І
                ],
            ),
            level3: 0x80,
        };
        let g2 = 1u16 << 13;
        assert_eq!(search_char(&km, 10, 0), Some('q'));
        assert_eq!(search_char(&km, 10, g2), Some('й'));
        assert_eq!(search_char(&km, 10, g2 | 1), Some('Й'));
        assert_eq!(search_char(&km, 11, g2), Some('і'));
        // Ctrl / Alt chords are shortcuts, never text.
        assert_eq!(search_char(&km, 10, g2 | 0x4), None);
        assert_eq!(search_char(&km, 10, 0x8), None);

        let mut text = String::new();
        for _ in 0..100 {
            push_search_char(&mut text, 'ї');
        }
        assert_eq!(text.chars().count(), SEARCH_MAX_CHARS);
        assert!(!push_search_char(&mut text, 'a'));
    }

    #[test]
    fn search_box_altgr_and_single_ua_layout() {
        // AltGr (Mod5) reaches the Ukrainian `ґ` on the `г` key; Caps Lock flips letters only.
        let km = SearchKeys {
            map: xkb::CoreKeymap::from_parts(10, 6, vec![0x75, 0x55, 0x06c7, 0x06e7, 0x06ad, 0x06bd]),
            level3: 0x80,
        };
        let g2 = 1u16 << 13;
        assert_eq!(search_char(&km, 10, g2 | 0x80), Some('ґ'));
        assert_eq!(search_char(&km, 10, g2 | 0x80 | 1), Some('Ґ'));
        assert_eq!(search_char(&km, 10, g2 | 2), Some('Г'));
        assert_eq!(search_char(&km, 10, 0), Some('u'));
        // Out-of-range keycodes and an empty keymap type nothing (no panic).
        assert_eq!(search_char(&km, 3, 0), None);
        assert_eq!(search_char(&km, 250, 0), None);
        let empty = SearchKeys { map: xkb::CoreKeymap::default(), level3: 0x80 };
        assert_eq!(search_char(&empty, 10, 0), None);
    }

    #[test]
    fn idle_window_sleeps_without_timeout() {
        // Pillar 3: with the inotify theme watcher the idle window never wakes on a timer.
        assert_eq!(ui_poll_timeout(false, true), -1);
        assert_eq!(ui_poll_timeout(true, true), 0);
        assert_eq!(ui_poll_timeout(false, false), 250);
    }
}
