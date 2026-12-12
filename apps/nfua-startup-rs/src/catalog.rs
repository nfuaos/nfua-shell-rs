//! Built-in NFUA OS startup item catalog, user catalog loader (`~/.config/nfua/startup/catalog.json`),
//! group ordering, and dynamic rename-wave variant table.

use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const GROUPS: &[&str] = &[
    "Shell & UI",
    "Tray apps",
    "Helpers",
    "System tweaks",
    "Xfce session",
    "Scheduled",
    "System items kept off",
    "Xfce items kept off",
    "Other",
];

pub const IGNORED_FILES: &[&str] = &[
    "nfua-startup-check.desktop",
    "autorunstuner-check.desktop",
    "xbindkeys.desktop",
];

pub const USER_FILE: &str = "catalog.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Xdg,
    XdgGen,
    KeptOff,
    UserUnit,
    SystemUnit,
    DropIn,
}

impl ItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xdg => "xdg",
            Self::XdgGen => "xdg-gen",
            Self::KeptOff => "kept-off",
            Self::UserUnit => "user-unit",
            Self::SystemUnit => "system-unit",
            Self::DropIn => "dropin",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "xdg" => Some(Self::Xdg),
            "xdg-gen" => Some(Self::XdgGen),
            "kept-off" => Some(Self::KeptOff),
            "user-unit" => Some(Self::UserUnit),
            "system-unit" => Some(Self::SystemUnit),
            "dropin" => Some(Self::DropIn),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PackagedOverride {
    pub kind: Option<ItemKind>,
    pub file: Option<String>,
    pub script: Option<String>,
    pub proof_unit: Option<String>,
    pub stop_units: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct CatalogItem {
    pub id: String,
    pub group: String,
    pub kind: ItemKind,
    pub file: Option<String>,
    pub sys_file: Option<String>,
    pub unit: Option<String>,
    pub unit_names: Vec<String>,
    pub unit_auto: Option<String>,
    pub proof_unit: Option<String>,
    pub name: String,
    pub owner: String,
    pub desc: String,
    pub script: Option<String>,
    pub template: Option<String>,
    pub quit: Vec<String>,
    pub match_exact: Vec<String>,
    pub match_args: Option<Vec<String>>,
    pub match_alt: Vec<Vec<String>>,
    pub match_prefix: Vec<String>,
    pub stop_units: Vec<String>,
    pub off_means: String,
    pub confirm: Option<String>,
    pub warn: Option<String>,
    pub warn_on: Option<String>,
    pub essential: bool,
    pub optional: bool,
    pub oneshot: bool,
    pub scheduled: bool,
    pub closes_windows: bool,
    pub user: bool,
    pub packaged: Option<PackagedOverride>,
}

impl CatalogItem {
    fn base(id: &str, group: &str, kind: ItemKind, name: &str, owner: &str) -> Self {
        Self {
            id: id.into(),
            group: group.into(),
            kind,
            file: None,
            sys_file: None,
            unit: None,
            unit_names: Vec::new(),
            unit_auto: None,
            proof_unit: None,
            name: name.into(),
            owner: owner.into(),
            desc: String::new(),
            script: None,
            template: None,
            quit: Vec::new(),
            match_exact: Vec::new(),
            match_args: None,
            match_alt: Vec::new(),
            match_prefix: Vec::new(),
            stop_units: Vec::new(),
            off_means: String::new(),
            confirm: None,
            warn: None,
            warn_on: None,
            essential: false,
            optional: false,
            oneshot: false,
            scheduled: false,
            closes_windows: false,
            user: false,
            packaged: None,
        }
    }

    fn file(mut self, f: &str) -> Self {
        self.file = Some(f.into());
        self
    }
    fn unit(mut self, u: &str) -> Self {
        self.unit = Some(u.into());
        self
    }
    fn proof_unit(mut self, u: &str) -> Self {
        self.proof_unit = Some(u.into());
        self
    }
    fn desc(mut self, d: &str) -> Self {
        self.desc = d.into();
        self
    }
    fn script(mut self, s: &str) -> Self {
        self.script = Some(s.into());
        self
    }
    fn quit(mut self, q: &[&str]) -> Self {
        self.quit = q.iter().map(|s| (*s).into()).collect();
        self
    }
    fn match_exact(mut self, m: &[&str]) -> Self {
        self.match_exact = m.iter().map(|s| (*s).into()).collect();
        self
    }
    fn match_args(mut self, m: &[&str]) -> Self {
        self.match_args = Some(m.iter().map(|s| (*s).into()).collect());
        self
    }
    fn match_alt(mut self, m: &[&[&str]]) -> Self {
        self.match_alt = m
            .iter()
            .map(|a| a.iter().map(|s| (*s).into()).collect())
            .collect();
        self
    }
    fn match_prefix(mut self, m: &[&str]) -> Self {
        self.match_prefix = m.iter().map(|s| (*s).into()).collect();
        self
    }
    fn stop_units(mut self, u: &[&str]) -> Self {
        self.stop_units = u.iter().map(|s| (*s).into()).collect();
        self
    }
    fn off_means(mut self, s: &str) -> Self {
        self.off_means = s.into();
        self
    }
    fn confirm(mut self, s: &str) -> Self {
        self.confirm = Some(s.into());
        self
    }
    fn warn(mut self, s: &str) -> Self {
        self.warn = Some(s.into());
        self
    }
    fn warn_on(mut self, s: &str) -> Self {
        self.warn_on = Some(s.into());
        self
    }
    fn essential(mut self) -> Self {
        self.essential = true;
        self
    }
    fn optional(mut self) -> Self {
        self.optional = true;
        self
    }
    fn oneshot(mut self) -> Self {
        self.oneshot = true;
        self
    }
    fn closes_windows(mut self) -> Self {
        self.closes_windows = true;
        self
    }
    fn packaged(mut self, p: PackagedOverride) -> Self {
        self.packaged = Some(p);
        self
    }
}

/// All built-in shell items matching `catalog.py` 1:1.
pub fn builtin_items() -> Vec<CatalogItem> {
    vec![
        // ---- Shell & UI
        CatalogItem::base("startmenu", "Shell & UI", ItemKind::Xdg, "Start menu (background)", "NFUA OS")
            .file("{config}/autostart/nfua-startmenu.desktop")
            .desc("Keeps the Start menu loaded so the Win key opens it in about 20 ms")
            .script("{projects}/nfua-startmenu/nfua-startmenu.py")
            .quit(&["python3", "{projects}/nfua-startmenu/nfua-startmenu.py", "--quit"])
            .off_means("The Win key and the panel button still work: the first press starts the menu (cold start, a few hundred ms) and it stays loaded after that."),

        CatalogItem::base("explorer", "Shell & UI", ItemKind::Xdg, "File Explorer (fast start)", "NFUA OS")
            .file("{config}/autostart/nfua-explorer-background.desktop")
            .desc("Keeps Explorer loaded so folders open at once")
            .script("{projects}/nfua-explorer/run.py")
            .quit(&["python3", "{projects}/nfua-explorer/run.py", "--quit"])
            .closes_windows()
            .off_means("Explorer still opens; the first window after login takes longer (cold start). Stopping it now closes open Explorer windows."),

        CatalogItem::base("photoviewer", "Shell & UI", ItemKind::Xdg, "Photo Viewer (background)", "NFUA OS")
            .file("{config}/autostart/nfua-photoviewer-background.desktop")
            .desc("Keeps Photo Viewer loaded so pictures open in ~30 ms")
            .script("{projects}/nfua-photoviewer/run.py")
            .quit(&["python3", "{projects}/nfua-photoviewer/run.py", "--quit"])
            .closes_windows()
            .off_means("Pictures still open in Photo Viewer; the first one after login takes ~250 ms longer. Stopping it now closes open Photo Viewer windows."),

        CatalogItem::base("fmproxy", "Shell & UI", ItemKind::Xdg, "Explorer as system file manager", "NFUA OS")
            .file("{config}/autostart/nfua-explorer-fmproxy.desktop")
            .desc("Answers the file-manager D-Bus names, so Show in folder, desktop icons and the Recycle Bin open in Explorer (other jobs go to Thunar)")
            .script("{projects}/nfua-explorer/fmproxy.py")
            .off_means("Not started at login, but D-Bus still starts it the first time an app asks for a folder (its activation files stay). To really give folders back to Thunar/Dolphin, see fmproxy's undo in the Explorer notes."),

        CatalogItem::base("searchd", "Shell & UI", ItemKind::UserUnit, "Search service (searchd + indexer)", "NFUA OS")
            .unit("nfua-search.service")
            .packaged(PackagedOverride {
                kind: Some(ItemKind::Xdg),
                file: Some("{config}/autostart/nfua-search-service.desktop".into()),
                script: Some("{projects}/nfua-search/searchd.py".into()),
                proof_unit: Some("nfua-search.service".into()),
                stop_units: Some(vec!["nfua-search.service".into()]),
            })
            .desc("Keeps the index of file names and contents up to date and answers every search: the Win+S flyout, the start menu's search box and Explorer's search bar")
            .off_means("No index-backed search: Win+S finds only apps, settings and the web, the start menu's box goes back to its own program search and Explorer crawls folders as before. The index stays on disk and is caught up when the service is started again."),

        CatalogItem::base("searchflyout", "Shell & UI", ItemKind::Xdg, "Search flyout (Win+S, background)", "NFUA OS")
            .file("{config}/autostart/nfua-search-flyout.desktop")
            .desc("Keeps the search flyout loaded so Win+S opens it at once")
            .script("{projects}/nfua-search/run.py")
            .match_args(&["--daemon"])
            .quit(&["python3", "{projects}/nfua-search/run.py", "--quit"])
            .off_means("Win+S and the taskbar's search button still work: the first press starts the flyout (about half a second) and it stays loaded after that."),

        CatalogItem::base("taskmgr", "Shell & UI", ItemKind::Xdg, "Task Manager (background)", "NFUA OS")
            .file("{config}/autostart/nfua-taskmgr.desktop")
            .desc("Keeps Task Manager loaded (hidden, practically no CPU) so Ctrl+Shift+Esc opens it at once and App history counts from login")
            .script("{home}/.local/bin/nfua-taskmgr")
            .quit(&["{home}/.local/bin/nfua-taskmgr", "--quit"])
            .closes_windows()
            .off_means("Task Manager still opens with Ctrl+Shift+Esc: the first press after login starts it (about 70 ms) and it stays loaded after that. App history then counts only from that first press. Stopping it now closes an open Task Manager window."),

        CatalogItem::base("alttab", "Shell & UI", ItemKind::Xdg, "Alt+Tab task switcher", "NFUA OS")
            .file("{config}/autostart/nfua-alttab.desktop")
            .desc("The Alt+Tab window switcher (its autostart entry starts it as a user unit)")
            .script("{projects}/nfua-alttab/nfua_alttab.py")
            .match_args(&["--daemon"])
            .match_alt(&[&["nfua-alttab", "--daemon"]])
            .quit(&["python3", "{projects}/nfua-alttab/nfua_alttab.py", "--quit"])
            .stop_units(&["nfua-alttab.service"])
            .off_means("The switcher won't start at login and Alt+Tab does nothing: xfwm4's own Alt+Tab binding was removed when it was installed.")
            .warn("To get xfwm4's own switcher back run {projects}/nfua-alttab/install.py --undo instead of only turning this off."),

        // ---- Tray apps
        CatalogItem::base("clipboard", "Tray apps", ItemKind::Xdg, "Clipboard History (Win+V)", "NFUA OS")
            .file("{config}/autostart/nfua-clipboard.desktop")
            .desc("Win+V clipboard flyout and history")
            .script("{projects}/nfua-clipboard/run.py")
            .quit(&["python3", "{projects}/nfua-clipboard/run.py", "--quit"])
            .off_means("The daemon stops and won't start at login. No other clipboard manager takes over. Win+V stays bound in keyboard shortcuts, so pressing it starts the daemon again."),

        CatalogItem::base("actioncenter", "Tray apps", ItemKind::Xdg, "Action Center", "NFUA OS")
            .file("{config}/autostart/nfua-actioncenter.desktop")
            .desc("Notification history and the Win+A panel")
            .script("{projects}/nfua-actioncenter/run.py")
            .quit(&["python3", "{projects}/nfua-actioncenter/run.py", "--quit"])
            .off_means("The Action Center is the notification server: with its autostart off, D-Bus still starts it on the first notification (that one shows a moment later), so notifications keep working. Stopping it now only lasts until the next notification.")
            .warn("To really stop it, turn the Xfce notification daemon (Xfce items kept off) back on and remove ~/.local/share/dbus-1/services/org.freedesktop.Notifications.service; otherwise D-Bus keeps starting the Action Center for notifications."),

        CatalogItem::base("eventwatcher", "Tray apps", ItemKind::Xdg, "Event Viewer tray watcher", "NFUA OS")
            .file("{config}/autostart/nfua-eventviewer-watcher.desktop")
            .desc("Tray badge and notifications for new Critical/Error events")
            .script("{projects}/nfua-eventviewer/watcher.py")
            .quit(&["python3", "{projects}/nfua-eventviewer/watcher.py", "--quit"])
            .off_means("No tray badge and no Critical-event notifications; the Event Viewer itself still works."),

        // ---- Helpers
        CatalogItem::base("snipdaemon", "Helpers", ItemKind::Xdg, "Screenshot tool (Print, Win+Shift+S)", "NFUA OS")
            .file("{config}/autostart/snip-daemon.desktop")
            .desc("Keeps the screenshot tool loaded so Print shows the overlay in ~17 ms (the autostart's `snip --start-daemon` runs `snip --daemon` as the user unit nfua-snip)")
            .script("{home}/.local/bin/snip")
            .match_args(&["--daemon"])
            .stop_units(&["nfua-snip.service", "snip-daemon.service"])
            .off_means("Print still works without it (one-shot mode), just slower (~250 ms before the overlay), and a drag started right away can miss. Snip starts its resident copy again 4 s after the first Print, so this only decides whether it is loaded at login."),

        CatalogItem::base("snipwatch", "Helpers", ItemKind::Xdg, "Snip Print watcher", "NFUA OS")
            .file("{config}/autostart/snip-print-watch.desktop")
            .desc("Makes Print work while an app holds the keyboard (menus, games, VMs)")
            .off_means("Print still works through Xfce's shortcut, but not while a menu, game or VM holds the keyboard."),

        CatalogItem::base("nfua-scroll", "Helpers", ItemKind::Xdg, "Mouse wheel speed", "NFUA OS")
            .file("{config}/autostart/nfua-scroll.desktop")
            .optional()
            .desc("Sets the wheel's lines per notch per application; the patched X input driver does the scaling")
            .match_exact(&["nfua-scroll-watch"])
            .off_means("The wheel scrolls 1 step per notch everywhere (plain wheel). Nothing else is affected."),

        CatalogItem::base("nfua-osd", "Helpers", ItemKind::Xdg, "Volume and brightness indicator", "NFUA OS")
            .file("{config}/autostart/nfua-osd.desktop")
            .optional()
            .desc("The pop-up that shows volume and brightness changes; stays loaded and idle while hidden")
            .script("{projects}/nfua-osd/run.py")
            .match_args(&["--daemon"])
            .off_means("The first volume key of a session starts the indicator (about 0.4 s late once). The keys still change the volume."),

        CatalogItem::base("nfua-cad", "Helpers", ItemKind::Xdg, "Ctrl+Alt+Del screen", "NFUA OS")
            .file("{config}/autostart/nfua-cad.desktop")
            .optional()
            .essential()
            .desc("The Ctrl+Alt+Del screen, built ahead so it shows in about 15 ms, also over a game that holds the keyboard")
            .script("{projects}/nfua-cad/run.py")
            .match_args(&["--daemon"])
            .off_means("Ctrl+Alt+Del starts the page cold (about 0.5 s), and the Win key helper's plain fallback menu shows first."),

        CatalogItem::base("nfua-power", "Helpers", ItemKind::Xdg, "Power button handler (Power Options)", "NFUA OS")
            .file("{config}/autostart/nfua-power.desktop")
            .optional()
            .essential()
            .desc("Holds logind's power-key inhibitor and does what Power Options says when the power button is pressed")
            .script("{projects}/nfua-power/run.py")
            .match_args(&["--daemon"])
            .warn("Turning it off makes the power button POWER OFF AT ONCE (logind's default), unless xfce4-power-manager runs. To go back use {projects}/nfua-power/install.py --undo instead.")
            .off_means("Turning it off makes the power button POWER OFF AT ONCE (logind default), unless xfce4-power-manager runs. Use `install.py --undo` instead of switching it off here."),

        CatalogItem::base("nfua-lockscreen", "Helpers", ItemKind::Xdg, "Lock screen (Win+L)", "NFUA OS")
            .file("{config}/autostart/nfua-lockscreen.desktop")
            .optional()
            .essential()
            .desc("The lock screen: locks on Win+L, on logind's Lock and when idle; the only NFUA OS screen locker")
            .script("{home}/.local/bin/nfua-lockscreen")
            .match_args(&["--daemon"])
            .warn("Win+L and the idle lock do nothing: the screen is never locked. To restore the previous locker use {projects}/nfua-lockscreen/install.py --undo instead.")
            .off_means("Win+L and the idle lock do nothing: the screen is never locked. Use `install.py --undo` to restore the previous locker instead of switching it off here."),

        CatalogItem::base("nfua-keys", "Helpers", ItemKind::Xdg, "Win key tap opens start menu", "NFUA OS")
            .file("{config}/autostart/nfua-keys.desktop")
            .optional()
            .desc("A lone tap of the Win key opens the Start menu (own helper, raw events, no fake key)")
            .match_exact(&["nfua-keys-watch"])
            .off_means("A Win key tap does nothing; Alt+F1 and the taskbar's Start button still open the menu. Win+key shortcuts are not affected."),

        CatalogItem::base("nfua-network-agent", "Helpers", ItemKind::Xdg, "Network password agent", "NFUA OS")
            .file("{config}/autostart/nfua-network-agent.desktop")
            .optional()
            .desc("Answers NetworkManager when a Wi-Fi, VPN or enterprise network needs a password")
            .script("{projects}/nfua-network/run.py")
            .match_args(&["--agent"])
            .off_means("Wi-Fi / VPN connections set to \"ask for the password\" cannot prompt, and passwords kept in the keyring are not handed to NetworkManager; passwords saved for this computer still work."),

        CatalogItem::base("nfua-keybinder-remaps", "Helpers", ItemKind::Xdg, "Key Binder key remaps", "NFUA OS")
            .file("{config}/autostart/nfua-keybinder-remaps.desktop")
            .optional()
            .oneshot()
            .desc("Loads the key-to-key remaps at sign-in (nfua-keybinder --apply-remaps --after-login); the entry exists only while a remap is set")
            .off_means("The remaps are not loaded at sign-in: keys behave as default until `nfua-keybinder --apply-remaps` is run."),

        CatalogItem::base("nfua-phonelink", "Helpers", ItemKind::Xdg, "Phone Link (background)", "NFUA OS")
            .file("{config}/autostart/nfua-phonelink-daemon.desktop")
            .optional()
            .desc("Shows the phone's notifications, files and clipboard on the PC (the autostart's `nfua-phonelink --start` runs it as the transient user unit nfua-phonelink)")
            .script("{projects}/nfua-phonelink/run.py")
            .match_args(&["--daemon"])
            .unit("nfua-phonelink")
            .stop_units(&["nfua-phonelink.service"])
            .off_means("Only Phone Link stops: no phone notifications, file transfers or shared clipboard until Phone Link is opened again. Nothing else is affected."),

        CatalogItem::base("nfua-games-steam-watch", "Helpers", ItemKind::Xdg, "Game Library: Steam setup", "NFUA OS")
            .file("{config}/autostart/nfua-games.desktop")
            .optional()
            .desc("Sets up newly installed Steam games while Steam is closed; runs only when the Game Library's automatic setup is switched on and ends at once otherwise")
            .script("{projects}/nfua-games/run.py")
            .match_args(&["--steam-watch"])
            .off_means("Newly installed Steam games are not set up automatically after sign-in; setting a game up from the Game Library still works. Safe to turn off."),

        CatalogItem::base("nfua-restore-result", "Helpers", ItemKind::Xdg, "Restore points: result after a restore", "NFUA OS")
            .file("{config}/autostart/nfua-restore-result.desktop")
            .optional()
            .oneshot()
            .desc("Shows a restore's result once after the sign-in that follows it; otherwise exits at once (~80 ms)")
            .off_means("After a restore, its result is not shown at sign-in; open Restore points to see it. Restoring itself is not affected."),

        CatalogItem::base("nfua-edge-grab", "Helpers", ItemKind::Xdg, "Window edge resize zone", "NFUA OS")
            .file("{config}/autostart/nfua-edge-grab.desktop")
            .packaged(PackagedOverride {
                file: Some("{config}/autostart/nfua-edge-grab.desktop".into()),
                ..Default::default()
            })
            .optional()
            .desc("An invisible 6 px zone outside every window border that resizes the window (8 px with the border)")
            .match_exact(&["nfua-edge-grab"])
            .stop_units(&["nfua-edge-grab.service"])
            .off_means("Under Xfce windows resize only on their visible 2 px border (or Alt+right-drag)."),

        CatalogItem::base("nfua-polkit-agent", "Helpers", ItemKind::Xdg, "Authentication agent", "NFUA OS")
            .file("{config}/autostart/nfua-polkit-agent.desktop")
            .optional()
            .essential()
            .desc("Shows the administrator password prompt when an app or setting asks for elevated privileges")
            .script("{projects}/nfua-polkit-agent/run.py")
            .match_args(&["--daemon"])
            .quit(&["python3", "{projects}/nfua-polkit-agent/run.py", "--quit"])
            .warn("Without the authentication agent, apps and settings that need administrator rights cannot ask for your password and fail immediately.")
            .off_means("No Polkit authentication agent starts at login, so admin password prompts (Device Manager, Services, Users, Firewall, Disk Management, Package updates) fail."),

        CatalogItem::base("nfua-presets", "Helpers", ItemKind::Xdg, "Performance Presets wheel", "NFUA OS")
            .file("{config}/autostart/nfua-presets.desktop")
            .optional()
            .desc("Keeps the Performance Presets wheel loaded so middle-clicking the desktop opens it at once (runs as the user unit nfua-presets-wheel)")
            .script("{projects}/nfua-presets/run.py")
            .match_args(&["--daemon"])
            .quit(&["python3", "{projects}/nfua-presets/run.py", "--quit"])
            .stop_units(&["nfua-presets-wheel.service"])
            .off_means("Middle-clicking the desktop still opens the wheel (cold start, a little slower once). Nothing is applied until you pick a preset."),

        CatalogItem::base("nfua-sticky", "Helpers", ItemKind::Xdg, "Sticky Notes", "NFUA OS")
            .file("{config}/autostart/nfua-sticky.desktop")
            .optional()
            .desc("Reopens open Sticky Notes and starts the tray entry at sign-in (user unit nfua-sticky-tray; exits at once when tray is off and no note was open)")
            .script("{projects}/nfua-sticky/run.py")
            .match_args(&["--restore"])
            .quit(&["python3", "{projects}/nfua-sticky/run.py", "--quit"])
            .stop_units(&["nfua-sticky-tray.service"])
            .off_means("Open Sticky Notes do not reopen at sign-in and no tray entry starts; Sticky Notes still opens from the Start menu."),

        CatalogItem::base("nfua-overlay", "Helpers", ItemKind::Xdg, "NFUA Overlay hotkeys", "NFUA OS")
            .file("{config}/autostart/nfua-overlay.desktop")
            .optional()
            .desc("Catches overlay hotkeys over games and shows the overlay status dot (user unit nfua-overlay-keys)")
            .match_prefix(&["nfua-overlay-x"])
            .stop_units(&["nfua-overlay-keys.service"])
            .off_means("Overlay hotkeys (Alt+Z, replay/record) do not listen at sign-in; opening NFUA Overlay from the Start menu still works."),

        // ---- Xfce session
        CatalogItem::base("xfce-session-target", "Xfce session", ItemKind::Xdg, "systemd session target (Xfce)", "Xfce session")
            .file("{config}/autostart/xfce-session-target.desktop")
            .optional()
            .oneshot()
            .essential()
            .proof_unit("xfce-graphical-session.target")
            .desc("Starts graphical-session.target under Xfce for user units ordered after it")
            .confirm("Xfce starts no graphical-session.target by itself: without this, user units ordered after it start without the graphical session being marked up.")
            .off_means("graphical-session.target is never reached under Xfce; units waiting for it start unordered or not at all."),

        CatalogItem::base("nfua-taskbar", "Xfce session", ItemKind::Xdg, "Taskbar", "NFUA OS")
            .file("{config}/autostart/nfua-taskbar.desktop")
            .essential()
            .desc("The taskbar: Start button, app buttons, tray, volume and clock; replaces the Xfce panel")
            .script("{projects}/nfua-taskbar/taskbar.py")
            .quit(&["python3", "{projects}/nfua-taskbar/taskbar.py", "--quit"])
            .confirm("The Xfce panel is no longer in the login start list, so with this off Xfce starts with no taskbar at all. To go back to the Xfce panel instead run: python3 {projects}/nfua-taskbar/install.py --undo")
            .off_means("Xfce logs in without any taskbar (the Xfce panel was taken out of the login start list). Use {projects}/nfua-taskbar/install.py --undo to get the Xfce panel back."),

        CatalogItem::base("nfua-desktop", "Xfce session", ItemKind::Xdg, "Desktop", "NFUA OS")
            .file("{config}/autostart/nfua-desktop.desktop")
            .essential()
            .desc("Wallpaper and desktop icons, built on File Explorer; replaces xfdesktop")
            .script("{projects}/nfua-desktop/desktop.py")
            .quit(&["python3", "{projects}/nfua-desktop/desktop.py", "--quit"])
            .confirm("xfdesktop is no longer in the login start list, so with this off Xfce starts with no wallpaper and no desktop icons at all. To go back to xfdesktop instead run: python3 {projects}/nfua-desktop/install.py --undo")
            .off_means("Xfce logs in without a desktop (no wallpaper, no icons; xfdesktop was taken out of the login start list). Use {projects}/nfua-desktop/install.py --undo to get xfdesktop back."),

        CatalogItem::base("xfce-lock", "Xfce session", ItemKind::KeptOff, "Xfce screen locker (old)", "Xfce session")
            .file("{config}/autostart/xfce4-screensaver.desktop")
            .optional()
            .essential()
            .desc("xfce4-screensaver as a lock-only locker, the one before the lock screen: the lock screen's install.py turned its autostart off (undo = install.py --undo)")
            .warn_on("Replaced by the lock screen: turning it back on while the lock screen runs gives two lockers. To go back use {projects}/nfua-lockscreen/install.py --undo instead.")
            .off_means("Without the NFUA OS lock screen, Lock and Win+L do nothing (no screen locker answers loginctl lock-session). Turning it off writes a Hidden=true override; the system entry stays."),

        // ---- System items kept off
        CatalogItem::base("sys-geoclue", "System items kept off", ItemKind::KeptOff, "GeoClue agent", "system (turned off)")
            .file("{config}/autostart/geoclue-demo-agent.desktop")
            .optional()
            .desc("Location service agent")
            .off_means("Stays off, as set earlier."),

        CatalogItem::base("sys-spice", "System items kept off", ItemKind::KeptOff, "SPICE guest agent", "system (turned off)")
            .file("{config}/autostart/spice-vdagent.desktop")
            .optional()
            .desc("Only useful inside a virtual machine")
            .off_means("Stays off, as set earlier."),

        CatalogItem::base("sys-xiccd", "System items kept off", ItemKind::KeptOff, "xiccd colour daemon", "login cleanup 2026-11-13")
            .file("{config}/autostart/xiccd.desktop")
            .optional()
            .desc("Loads ICC colour profiles for X screens (Xfce)")
            .off_means("Stays off; no ICC profiles are installed, so it had nothing to load."),

        // ---- Xfce items kept off
        CatalogItem::base("xfce-clipman", "Xfce items kept off", ItemKind::KeptOff, "Xfce Clipman", "Xfce (turned off)")
            .file("{config}/autostart/xfce4-clipman-plugin-autostart.desktop")
            .optional()
            .desc("Xfce's clipboard manager")
            .warn_on("Clipboard History (Win+V) already manages the clipboard: two managers fight over restoring the clipboard.")
            .off_means("Stays off; Clipboard History (Win+V) is the clipboard manager."),

        CatalogItem::base("xfce-power-manager", "Xfce items kept off", ItemKind::KeptOff, "Xfce power manager", "Xfce (turned off by Power Options)")
            .file("{config}/autostart/xfce4-power-manager.desktop")
            .optional()
            .desc("xfce4-power-manager; replaced by Power Options after its install.py")
            .warn_on("Power Options' handler owns the power button: with both on, both act on it. To go back use {projects}/nfua-power/install.py --undo instead.")
            .off_means("The power button powers off at once unless Power Options' handler runs."),

        CatalogItem::base("xfce-notifyd", "Xfce items kept off", ItemKind::KeptOff, "Xfce notification daemon", "Xfce")
            .file("{config}/autostart/xfce4-notifyd.desktop")
            .optional()
            .desc("Xfce's notification popups (xfce4-notifyd)")
            .warn_on("Under Xfce the Action Center is the notification server (D-Bus starts it through ~/.local/share/dbus-1/services/org.freedesktop.Notifications.service). Only one program can own notifications: with notifyd on too, whichever starts first wins.")
            .off_means("Stays off; the Action Center owns notifications under Xfce."),
    ]
}

#[derive(Debug, Clone)]
pub struct Catalog {
    pub items: Vec<CatalogItem>,
    pub ignored_files: HashSet<String>,
    pub user_file: PathBuf,
    pub user_ids: Vec<String>,
    pub errors: Vec<String>,
}

pub fn groups_for(items: &[CatalogItem]) -> Vec<String> {
    let mut out: Vec<String> = GROUPS
        .iter()
        .filter(|g| **g != "Other")
        .map(|s| (*s).to_string())
        .collect();
    for it in items {
        if it.group != "Other" && !out.iter().any(|g| g == &it.group) {
            out.push(it.group.clone());
        }
    }
    out.push("Other".into());
    out
}

fn parse_str_list(obj: &serde_json::Map<String, Value>, key: &str, iid: &str) -> Result<Option<Vec<String>>, String> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    let Some(arr) = val.as_array() else {
        return Err(format!("{iid}: {key} must be a list of strings"));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(format!("{iid}: {key} must be a list of strings"));
        };
        out.push(s.to_string());
    }
    Ok(Some(out))
}

fn is_plain_file_name(s: &str, ext: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.starts_with('.')
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
        && !s.chars().any(char::is_control)
        && s.ends_with(ext)
        && s.len() > ext.len()
}

fn is_dropin_dir_name(s: &str) -> bool {
    let Some(stem) = s.strip_suffix(".d") else {
        return false;
    };
    !stem.is_empty()
        && stem != "."
        && stem != ".."
        && !stem.starts_with('.')
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@' | ':'))
}

fn strip_config_template_prefix(f: &str) -> Option<&str> {
    f.strip_prefix("{config}/")
        .or_else(|| f.strip_prefix("{home}/.config/"))
}

/// Restrict user `catalog.json` paths to `{config}/autostart/*.desktop` (or `{home}/.config/...`)
/// and `{config}/systemd/user/<unit>.d/*.conf` drop-ins.
pub fn validate_user_catalog_file(kind: ItemKind, f: &str) -> Result<(), String> {
    if f.is_empty()
        || f.contains('\0')
        || f.contains('\\')
        || Path::new(f)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir))
    {
        return Err("file must not be empty or contain '..' or '\\'".into());
    }
    let Some(rel) = strip_config_template_prefix(f) else {
        return Err(
            "user entry file must be inside {config}/autostart/*.desktop or {config}/systemd/user/*.d/*.conf"
                .into(),
        );
    };
    match kind {
        ItemKind::Xdg | ItemKind::XdgGen | ItemKind::KeptOff => {
            let Some(fname) = rel.strip_prefix("autostart/") else {
                return Err("user autostart entry file must be {config}/autostart/<name>.desktop".into());
            };
            if !is_plain_file_name(fname, ".desktop") {
                return Err("user autostart entry file must be a direct *.desktop file in {config}/autostart/".into());
            }
            Ok(())
        }
        ItemKind::DropIn => {
            let Some(rest) = rel.strip_prefix("systemd/user/") else {
                return Err("user drop-in file must be {config}/systemd/user/<unit>.d/<name>.conf".into());
            };
            let Some((dir, fname)) = rest.split_once('/') else {
                return Err("user drop-in file must be {config}/systemd/user/<unit>.d/<name>.conf".into());
            };
            if !is_dropin_dir_name(dir) || !is_plain_file_name(fname, ".conf") {
                return Err("user drop-in file must match {config}/systemd/user/<unit>.d/<name>.conf".into());
            }
            Ok(())
        }
        ItemKind::UserUnit | ItemKind::SystemUnit => {
            Err("unit entries cannot specify a file path".into())
        }
    }
}

fn parse_user_item(v: &Value, taken: &HashSet<String>) -> Result<CatalogItem, String> {
    let Some(obj) = v.as_object() else {
        return Err("not an object".into());
    };
    let iid = match obj.get("id").and_then(|x| x.as_str()) {
        Some(s) if !s.is_empty() && !s.starts_with("other:") => s.to_string(),
        other => return Err(format!("bad id {other:?}")),
    };
    if taken.contains(&iid) {
        return Err(format!("id '{iid}' is already used"));
    }
    let kind_str = obj.get("kind").and_then(|x| x.as_str()).unwrap_or("");
    let Some(kind) = ItemKind::parse(kind_str) else {
        return Err(format!("{iid}: unknown kind '{kind_str}'"));
    };
    let name = match obj.get("name").and_then(|x| x.as_str()) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => return Err(format!("{iid}: name missing")),
    };
    let group = match obj.get("group").and_then(|x| x.as_str()) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => return Err(format!("{iid}: group missing")),
    };
    if matches!(kind, ItemKind::Xdg | ItemKind::XdgGen | ItemKind::KeptOff | ItemKind::DropIn)
        && obj.get("file").and_then(|x| x.as_str()).is_none()
    {
        return Err(format!("{iid}: file missing"));
    }
    // Restrict user catalog entries strictly to ~/.config/autostart/*.desktop and user systemd
    // drop-ins (~/.config/systemd/user/*.d/*.conf) so pasted or tampered catalogs cannot target
    // arbitrary files outside autostart or user systemd drop-ins.
    if let Some(f) = obj.get("file").and_then(|x| x.as_str()) {
        if let Err(why) = validate_user_catalog_file(kind, f) {
            return Err(format!("{iid}: {why}"));
        }
    }
    if obj.get("file").is_some_and(|v| !v.is_string() && !v.is_null()) {
        return Err(format!("{iid}: file must be a string"));
    }
    if let Some(u) = obj.get("unit").and_then(|x| x.as_str()) {
        if u.is_empty() || u.contains('/') || u.contains('\0') {
            return Err(format!("{iid}: unit must be a plain unit name"));
        }
    }
    if matches!(kind, ItemKind::UserUnit | ItemKind::SystemUnit)
        && obj.get("unit").and_then(|x| x.as_str()).is_none()
    {
        return Err(format!("{iid}: unit missing"));
    }

    let quit = parse_str_list(obj, "quit", &iid)?.unwrap_or_default();
    let match_exact = parse_str_list(obj, "match", &iid)?.unwrap_or_default();
    let match_args = parse_str_list(obj, "match_args", &iid)?;
    let match_prefix = parse_str_list(obj, "match_prefix", &iid)?.unwrap_or_default();
    let stop_units = parse_str_list(obj, "stop_units", &iid)?.unwrap_or_default();

    let mut it = CatalogItem::base(
        &iid,
        &group,
        kind,
        &name,
        obj.get("owner").and_then(|x| x.as_str()).unwrap_or(""),
    );
    it.file = obj.get("file").and_then(|x| x.as_str()).map(String::from);
    it.unit = obj.get("unit").and_then(|x| x.as_str()).map(String::from);
    it.proof_unit = obj.get("proof_unit").and_then(|x| x.as_str()).map(String::from);
    it.desc = obj.get("desc").and_then(|x| x.as_str()).unwrap_or("").to_string();
    it.script = obj.get("script").and_then(|x| x.as_str()).map(String::from);
    it.template = obj.get("template").and_then(|x| x.as_str()).map(String::from);
    it.quit = quit;
    it.match_exact = match_exact;
    it.match_args = match_args;
    it.match_prefix = match_prefix;
    it.stop_units = stop_units;
    it.off_means = obj.get("off_means").and_then(|x| x.as_str()).unwrap_or("").to_string();
    it.confirm = obj.get("confirm").and_then(|x| x.as_str()).map(String::from);
    it.warn = obj.get("warn").and_then(|x| x.as_str()).map(String::from);
    it.warn_on = obj.get("warn_on").and_then(|x| x.as_str()).map(String::from);
    it.essential = obj.get("essential").and_then(|x| x.as_bool()).unwrap_or(false);
    it.optional = obj.get("optional").and_then(|x| x.as_bool()).unwrap_or(false);
    it.oneshot = obj.get("oneshot").and_then(|x| x.as_bool()).unwrap_or(false);
    it.scheduled = obj.get("scheduled").and_then(|x| x.as_bool()).unwrap_or(false);
    it.closes_windows = obj.get("closes_windows").and_then(|x| x.as_bool()).unwrap_or(false);
    it.user = true;
    Ok(it)
}

/// Load built-in items merged with `<app_config>/catalog.json`.
pub fn load(app_config: &Path) -> Catalog {
    let user_file = app_config.join(USER_FILE);
    let mut items = builtin_items();
    let mut ignored: HashSet<String> = IGNORED_FILES.iter().map(|s| (*s).to_string()).collect();
    let mut errors = Vec::new();
    let mut user_ids = Vec::new();

    if user_file.exists() {
        match fs::read_to_string(&user_file) {
            Ok(txt) => match serde_json::from_str::<Value>(&txt) {
                Ok(raw) => {
                    let obj_val = if raw.is_array() {
                        serde_json::json!({ "items": raw })
                    } else if raw.is_object() {
                        raw
                    } else {
                        errors.push(format!("{}: expected an object with \"items\"", user_file.display()));
                        serde_json::json!({})
                    };
                    if let Some(obj) = obj_val.as_object() {
                        let mut taken: HashSet<String> = items.iter().map(|i| i.id.clone()).collect();
                        if let Some(arr) = obj.get("items").and_then(|x| x.as_array()) {
                            for entry in arr {
                                match parse_user_item(entry, &taken) {
                                    Ok(it) => {
                                        taken.insert(it.id.clone());
                                        user_ids.push(it.id.clone());
                                        items.push(it);
                                    }
                                    Err(e) => errors.push(e),
                                }
                            }
                        }
                        if let Some(ig) = obj.get("ignored_files").and_then(|x| x.as_array()) {
                            for v in ig {
                                if let Some(s) = v.as_str() {
                                    ignored.insert(s.to_string());
                                }
                            }
                        }
                    }
                }
                Err(e) => errors.push(format!("{}: {e}", user_file.display())),
            },
            Err(e) => errors.push(format!("{}: {e}", user_file.display())),
        }
    }

    Catalog {
        items,
        ignored_files: ignored,
        user_file,
        user_ids,
        errors,
    }
}

/// Dynamic rename table `{name: [new_name, old_names...]}` loaded from `<projects>/nfua-shell/legacy-names.txt`
/// if present (zero hardcoded legacy brand names in source).
pub type RenameTable = BTreeMap<String, Vec<String>>;

pub fn load_rename_table(projects_dir: &Path) -> RenameTable {
    let mut out: RenameTable = BTreeMap::new();
    let candidates = [
        projects_dir.join("nfua-shell").join("legacy-names.txt"),
        PathBuf::from("/usr/share/nfua/legacy-names.txt"),
    ];
    let mut raw_folder: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in &candidates {
        let Ok(txt) = fs::read_to_string(path) else {
            continue;
        };
        for line in txt.lines() {
            let body = line.split('#').next().unwrap_or("").trim();
            let words: Vec<&str> = body.split_whitespace().collect();
            if words.len() >= 3 && words[0] == "folder" {
                let entry = raw_folder.entry(words[1].to_string()).or_default();
                for &old in &words[2..] {
                    if old != words[1] && !entry.iter().any(|x| x == old) {
                        entry.push(old.to_string());
                    }
                }
            }
        }
    }
    for (new_name, olds) in raw_folder {
        if olds.is_empty() {
            continue;
        }
        let mut all = Vec::with_capacity(1 + olds.len());
        all.push(new_name);
        all.extend(olds);
        for name in &all {
            out.insert(name.clone(), all.clone());
        }
    }
    out
}

pub fn name_variants(name: &str, table: &RenameTable) -> Vec<String> {
    let mut best: Option<&str> = None;
    for key in table.keys() {
        let matches = name == key
            || name
                .strip_prefix(key.as_str())
                .map(|rest| rest.starts_with('-') || rest.starts_with('.'))
                .unwrap_or(false);
        if matches && best.map(|b| key.len() > b.len()).unwrap_or(true) {
            best = Some(key.as_str());
        }
    }
    let Some(b) = best else {
        return vec![name.to_string()];
    };
    let rest = &name[b.len()..];
    table
        .get(b)
        .map(|list| list.iter().map(|n| format!("{n}{rest}")).collect())
        .unwrap_or_else(|| vec![name.to_string()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_catalog_has_core_items_and_groups() {
        let items = builtin_items();
        assert!(items.len() >= 30);
        let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
        for req in [
            "startmenu",
            "explorer",
            "photoviewer",
            "searchd",
            "searchflyout",
            "taskmgr",
            "clipboard",
            "actioncenter",
            "snipdaemon",
            "snipwatch",
            "nfua-taskbar",
            "nfua-desktop",
        ] {
            assert!(ids.contains(&req), "missing built-in item {req}");
        }
        let grps = groups_for(&items);
        assert_eq!(grps.first().map(String::as_str), Some("Shell & UI"));
        assert_eq!(grps.last().map(String::as_str), Some("Other"));
    }

    #[test]
    fn name_variants_matches_longest_prefix() {
        let mut tb = RenameTable::new();
        tb.insert("nfua-edge-grab".into(), vec!["nfua-edge-grab".into(), "edge-grab".into()]);
        tb.insert("edge-grab".into(), vec!["nfua-edge-grab".into(), "edge-grab".into()]);
        assert_eq!(
            name_variants("edge-grab.desktop", &tb),
            vec!["nfua-edge-grab.desktop", "edge-grab.desktop"]
        );
        assert_eq!(name_variants("unrelated.desktop", &tb), vec!["unrelated.desktop"]);
    }

    fn load_with(name: &str, body: &[u8]) -> Catalog {
        let dir = std::env::temp_dir().join(format!("nfua-startup-cat-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(USER_FILE), body).unwrap();
        let cat = load(&dir);
        let _ = fs::remove_dir_all(&dir);
        cat
    }

    #[test]
    fn corrupt_user_catalog_keeps_builtins_and_reports() {
        let n = builtin_items().len();
        for (tag, body) in [
            ("empty", &b""[..]),
            ("truncated", &b"{\"items\": [{\"id\": \"x\""[..]),
            ("scalar", &b"42"[..]),
            ("badutf8", &b"\xff\xfe{\"items\":[]}"[..]),
            ("wrongtypes", &b"{\"items\": 7, \"ignored_files\": \"nope\"}"[..]),
        ] {
            let cat = load_with(tag, body);
            assert_eq!(cat.items.len(), n, "{tag}: built-ins must survive");
            assert!(cat.user_ids.is_empty(), "{tag}");
            if tag != "wrongtypes" {
                assert!(!cat.errors.is_empty(), "{tag}: error must be reported");
            }
        }
    }

    #[test]
    fn user_items_are_validated() {
        let body = br#"{"items": [
            {"id": "ok", "kind": "xdg", "name": "Ok", "group": "Other", "file": "{config}/autostart/ok.desktop"},
            {"id": "ok_dropin", "kind": "dropin", "name": "Drop", "group": "Other", "file": "{config}/systemd/user/demo.service.d/override.conf"},
            {"id": "ok", "kind": "xdg", "name": "Dup", "group": "Other", "file": "{config}/autostart/dup.desktop"},
            {"id": "trav", "kind": "xdg", "name": "T", "group": "Other", "file": "{config}/autostart/../../.profile"},
            {"id": "etcfile", "kind": "xdg", "name": "E", "group": "Other", "file": "/etc/passwd"},
            {"id": "bashrc", "kind": "xdg", "name": "B", "group": "Other", "file": "{home}/.bashrc"},
            {"id": "badext", "kind": "xdg", "name": "X2", "group": "Other", "file": "{config}/autostart/evil.sh"},
            {"id": "badunitfile", "kind": "dropin", "name": "D2", "group": "Other", "file": "{config}/systemd/user/demo.service"},
            {"id": "unit", "kind": "user-unit", "name": "U", "group": "Other", "unit": "../evil.service"},
            {"id": "other:x", "kind": "xdg", "name": "X", "group": "Other", "file": "a"},
            {"id": "q", "kind": "xdg", "name": "Q", "group": "Other", "file": "a", "quit": [1, 2]},
            {"id": "k", "kind": "nonsense", "name": "K", "group": "Other"},
            "not an object",
            {"id": "", "kind": "xdg"}
        ]}"#;
        let cat = load_with("validate", body);
        assert_eq!(cat.user_ids, vec!["ok".to_string(), "ok_dropin".to_string()]);
        assert_eq!(cat.errors.len(), 12, "{:?}", cat.errors);
    }
}
