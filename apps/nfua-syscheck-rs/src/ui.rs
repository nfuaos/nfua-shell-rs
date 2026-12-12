//! Modern **C6 — Titanium Neon** (Code C Plush Shapes) native X11 MIT-SHM HiDPI UI
//! for System Check (`nfua-syscheck`), built on `nfua_common_rs::modern_ui`.

use crate::audio_net::{self, AudioNetScan};
use crate::eac::{self, EacGate, EacScan};
use crate::esports_grade::{self, CheckState, EsportsGradeReport, Grade};
use crate::gpu_display::{self, GpuDisplayScan};
use crate::hw_audit::{self, HwAuditScan};
use crate::processes::{self, ActionResult, ProcFinding, ProcessScan};
use crate::settings::{self, APP, CFG_APP, DISPLAY_NAME, VERSION};
use crate::shell_report::{self, FullReportData, ShellScan};
use crate::storage_mem::{self, QuickRamTestResult, StorageMemScan};
use crate::{safety, watchdog};

use nfua_common_rs::cli;
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, LineServer};
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};

use serde_json::{json, Map, Value};
use std::env;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

#[path = "stress_ui.rs"]
mod stress_ui;
#[path = "checkup_ui.rs"]
mod checkup_ui;

const TABS: [&str; 7] = [
    "Processes, GPU & Gaming",
    "Graphics, Display & Video",
    "Audio & Network",
    "Storage, Memory & Packages",
    "Shell Integrity & Export",
    "Stress & Stability",
    "Full PC Checkup",
];

const TAB_HEADINGS: [&str; 7] = [
    "Processes, GPU & Gaming",
    "Graphics, Display & Video",
    "Audio & Network",
    "Storage, Memory & Packages",
    "Shell Integrity & Support Export",
    "Stress & Stability Lab",
    "1-Click Full PC Checkup",
];

const TAB_SLOTS: [&str; 7] = [
    "symbol.diagnostic",
    "symbol.monitor",
    "symbol.network",
    "symbol.backup",
    "symbol.shield",
    "symbol.stress",
    "symbol.checkup",
];

/// Index of the Stress & Stability tab (same value as `crate::STRESS_TAB`).
const STRESS_TAB: usize = crate::STRESS_TAB;
/// Index of the Full PC Checkup tab (same value as `crate::CHECKUP_TAB`).
const CHECKUP_TAB: usize = crate::CHECKUP_TAB;

const WATCHDOG_MODES: [(&str, &str); 2] = [
    ("notify", "Notify in Action Center (default, safest)"),
    ("autoclose", "Auto-close clearly stuck idle hidden GPU apps"),
];

/// Index of the EAC readiness entry in `build_diagnostics`.
const EAC_ITEM: usize = 11;

const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckSeverity {
    Pass,
    Info,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilterMode {
    All,
    Issues,
    Warnings,
    Passed,
}

#[derive(Debug, Clone)]
struct DiagnosticItem {
    tab_idx: usize,
    category: &'static str,
    title: &'static str,
    severity: CheckSeverity,
    detail: String,
    action: Option<(HitId, &'static str, BtnKind)>,
}

#[derive(Debug, Clone, Copy)]
struct HealthSummary {
    total: usize,
    passed: usize,
    warnings: usize,
    errors: usize,
    score: u32,
    overall: CheckSeverity,
    scanning: bool,
}

#[derive(Debug, Clone, Copy)]
struct Palette {
    tok: ModernTokens,
    accent_hover: Rgb,
    nav_sel_border: Rgb,
    text_disabled: Rgb,
    info_vivid: Rgb,
    good_fg: Rgb,
    warn_fg: Rgb,
    bad_fg: Rgb,
    info_fg: Rgb,
    good_bg: Rgb,
    warn_bg: Rgb,
    bad_bg: Rgb,
    info_bg: Rgb,
    good_border: Rgb,
    warn_border: Rgb,
    bad_border: Rgb,
    info_border: Rgb,
    gate_bg: Rgb,
    gate_border: Rgb,
}

impl Palette {
    fn from_mode(light: bool, accent_hex: &str) -> Self {
        let tok = ModernTokens::from_mode_accent(light, accent_hex);
        let accent_hover = if light {
            mix_rgb(tok.accent, (0, 0, 0), 0.12)
        } else {
            mix_rgb(tok.accent, (255, 255, 255), 0.14)
        };
        let nav_sel_border = mix_rgb(tok.border, tok.accent, if light { 0.30 } else { 0.46 });
        let text_disabled = mix_rgb(tok.muted, tok.card, 0.42);
        let info_vivid: Rgb = if light {
            (2, 132, 199)
        } else {
            (56, 189, 248)
        };

        let (good_fg, warn_fg, bad_fg, info_fg) = if light {
            (
                mix_rgb(tok.success, (0, 0, 0), 0.28),
                mix_rgb(tok.warning, (0, 0, 0), 0.34),
                mix_rgb(tok.danger, (0, 0, 0), 0.12),
                mix_rgb(info_vivid, (0, 0, 0), 0.18),
            )
        } else {
            (
                mix_rgb(tok.success, (255, 255, 255), 0.14),
                mix_rgb(tok.warning, (255, 255, 255), 0.14),
                mix_rgb(tok.danger, (255, 255, 255), 0.20),
                mix_rgb(info_vivid, (255, 255, 255), 0.12),
            )
        };

        let bg_mix = if light { 0.12 } else { 0.18 };
        let bdr_mix = if light { 0.34 } else { 0.44 };
        let good_bg = mix_rgb(tok.card, tok.success, bg_mix);
        let warn_bg = mix_rgb(tok.card, tok.warning, if light { 0.14 } else { 0.18 });
        let bad_bg = mix_rgb(tok.card, tok.danger, if light { 0.12 } else { 0.20 });
        let info_bg = mix_rgb(tok.card, info_vivid, bg_mix);

        let good_border = mix_rgb(tok.border, tok.success, bdr_mix);
        let warn_border = mix_rgb(tok.border, tok.warning, bdr_mix);
        let bad_border = mix_rgb(tok.border, tok.danger, bdr_mix);
        let info_border = mix_rgb(tok.border, info_vivid, bdr_mix);

        let gate_bg = mix_rgb(tok.card, tok.warning, if light { 0.16 } else { 0.22 });
        let gate_border = mix_rgb(tok.border, tok.warning, 0.55);

        Self {
            tok,
            accent_hover,
            nav_sel_border,
            text_disabled,
            info_vivid,
            good_fg,
            warn_fg,
            bad_fg,
            info_fg,
            good_bg,
            warn_bg,
            bad_bg,
            info_bg,
            good_border,
            warn_border,
            bad_border,
            info_border,
            gate_bg,
            gate_border,
        }
    }

    fn badge_colors(&self, sev: CheckSeverity) -> (&'static str, Rgb, Rgb, Rgb, Rgb) {
        match sev {
            CheckSeverity::Pass => (
                crate::i18n::severity_badge("PASS"),
                self.good_bg,
                self.good_border,
                self.good_fg,
                self.tok.success,
            ),
            CheckSeverity::Warn => (
                crate::i18n::severity_badge("WARN"),
                self.warn_bg,
                self.warn_border,
                self.warn_fg,
                self.tok.warning,
            ),
            CheckSeverity::Fail => (
                crate::i18n::severity_badge("FAIL"),
                self.bad_bg,
                self.bad_border,
                self.bad_fg,
                self.tok.danger,
            ),
            CheckSeverity::Info => (
                crate::i18n::severity_badge("INFO"),
                self.info_bg,
                self.info_border,
                self.info_fg,
                self.info_vivid,
            ),
        }
    }

    fn severity_dot(&self, sev: CheckSeverity) -> Rgb {
        match sev {
            CheckSeverity::Pass => self.tok.success,
            CheckSeverity::Warn => self.tok.warning,
            CheckSeverity::Fail => self.tok.danger,
            CheckSeverity::Info => self.info_vivid,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitId {
    Tab(usize),
    Filter(FilterMode),
    HeroPill(FilterMode),
    OpenCheckTab(usize),
    RunAllChecks,
    ScanEsports,
    ScanProcs,
    ProcRow(usize),
    CloseProc,
    IgnoreProc,
    ScanGpu,
    RunVramTest,
    RestartAudio,
    ProbeNet,
    FlushDns,
    ScanStorageSmart,
    RepairPackages,
    StartRamTest,
    CancelRamTest,
    BootMemtest,
    RunDoctor,
    RestartShellSvc,
    ToggleWatchdog,
    WatchdogCombo,
    WatchdogChoice(usize),
    EacGate(usize),
    CopyEacFix,
    CopyReport,
    SaveReport,
    PageScrollbar,
    StressMode(usize),
    StressDur(usize),
    StressOpt(usize),
    StressStartStop,
    CheckupRun,
    CheckupMode(bool),
    CheckupOpen(usize),
}

#[derive(Debug, Clone, Copy)]
enum BtnKind {
    Primary,
    Secondary,
    Danger,
}

#[derive(Debug, Clone, Copy)]
struct CardBtn<'a> {
    id: HitId,
    label: &'a str,
    kind: BtnKind,
    enabled: bool,
}

#[derive(Debug, Clone, Copy)]
struct HitZone {
    id: HitId,
    rect: Rect,
    enabled: bool,
}

enum WorkerMsg {
    Esports(u64, EsportsGradeReport),
    Tab1(u64, ProcessScan, HwAuditScan, EacScan),
    Tab2(u64, GpuDisplayScan),
    Tab3(u64, AudioNetScan),
    Tab4(u64, StorageMemScan),
    Tab5(u64, ShellScan),
    RamProgress(usize, usize),
    RamDone(QuickRamTestResult),
    VramDone(gpu_display::QuickVramTestResult),
    ActionDone(String, ActionResult),
    /// The stress supervisor took a sample (or finished).
    StressTick,
    /// Full PC Checkup progress.
    Checkup(crate::checkup::Event),
    CheckupDone(Box<crate::checkup::Report>),
}

/// Main-tab fix/action buttons that arm on `ButtonPress` and fire strictly on matching
/// `ButtonRelease` (dragging off cancels).
fn is_main_mouseup_hit(h: HitId) -> bool {
    matches!(
        h,
        HitId::CloseProc
            | HitId::IgnoreProc
            | HitId::RestartAudio
            | HitId::FlushDns
            | HitId::RepairPackages
            | HitId::BootMemtest
            | HitId::RestartShellSvc
            | HitId::RunVramTest
            | HitId::StartRamTest
            | HitId::ToggleWatchdog
    )
}

thread_local! {
    static RENDER_PRESSED_HIT: std::cell::Cell<Option<HitId>> = const { std::cell::Cell::new(None) };
}

// ---------------------------------------------------------------------------
// Diagnostic Summary & Health Score Model
// ---------------------------------------------------------------------------

fn build_diagnostics(data: &FullReportData) -> Vec<DiagnosticItem> {
    let mut items = Vec::with_capacity(12);

    // 0: Processes & hidden GPU handles
    let (p_sev, p_det) = match &data.processes {
        None => (
            CheckSeverity::Info,
            "Scanning running processes, hidden GPU handles, and Wine/Proton helpers…".to_string(),
        ),
        Some(p) => {
            let n_stuck = p.stuck_gpu.len();
            let n_orph = p.orphans.len();
            let n_wake = if p.is_laptop { p.high_wakeup.len() } else { 0 };
            if n_stuck > 0 || n_orph > 0 {
                (
                    CheckSeverity::Warn,
                    format!(
                        "{n_stuck} stuck hidden GPU process(es) and {n_orph} orphaned helper(s) detected."
                    ),
                )
            } else if n_wake > 0 {
                (
                    CheckSeverity::Info,
                    format!(
                        "No stuck GPU processes; {n_wake} high-wakeup background process(es) noted."
                    ),
                )
            } else {
                (
                    CheckSeverity::Pass,
                    "0 stuck hidden GPU processes and 0 orphaned game helpers.".to_string(),
                )
            }
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 0,
        category: "Processes",
        title: "Invisible GPU Processes & Game Leftovers",
        severity: p_sev,
        detail: p_det,
        action: Some((HitId::ScanProcs, "Re-scan", BtnKind::Secondary)),
    });

    // 1: Gaming Hardware Path & Latency Audit
    let (h_sev, h_det) = match &data.hw_audit {
        None => (
            CheckSeverity::Info,
            "Auditing USB controller topology and PCIe link widths…".to_string(),
        ),
        Some(hw) => {
            let usb_warn = hw
                .usb_peripherals
                .iter()
                .filter(|u| u.severity == "warn")
                .count();
            let pcie_warn = hw
                .pcie_devices
                .iter()
                .filter(|p| p.status == "warn")
                .count();
            let any_info = hw
                .usb_peripherals
                .iter()
                .any(|u| u.severity == "info")
                || hw.pcie_devices.iter().any(|p| p.status == "info");
            if hw.has_warnings {
                (
                    CheckSeverity::Warn,
                    format!(
                        "{usb_warn} USB latency warning(s), {pcie_warn} PCIe link warning(s) across {} device(s).",
                        hw.usb_peripherals.len() + hw.pcie_devices.len()
                    ),
                )
            } else if any_info {
                (
                    CheckSeverity::Info,
                    format!(
                        "{} USB peripheral(s) and {} PCIe device(s) audited (informational topology notes).",
                        hw.usb_peripherals.len(),
                        hw.pcie_devices.len()
                    ),
                )
            } else {
                (
                    CheckSeverity::Pass,
                    format!(
                        "{} USB peripheral(s) and {} PCIe device(s) on direct healthy links.",
                        hw.usb_peripherals.len(),
                        hw.pcie_devices.len()
                    ),
                )
            }
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 0,
        category: "Hardware",
        title: "Gaming Hardware Path & Latency Audit",
        severity: h_sev,
        detail: h_det,
        action: None,
    });

    // 2: GPU Driver, Decode & Vulkan
    let (g_sev, g_det) = match &data.gpu_display {
        None => (
            CheckSeverity::Info,
            "Inspecting DRM adapters, Vulkan ICDs, and hardware video decode…".to_string(),
        ),
        Some(gd) => {
            let real_count = gd.cards.iter().filter(|c| c.real_gpu).count();
            if real_count == 0 {
                (
                    CheckSeverity::Fail,
                    "No hardware GPU driver detected (software rendering fallback risk).".to_string(),
                )
            } else if gd.vulkan_icds.is_empty() {
                (
                    CheckSeverity::Warn,
                    format!(
                        "Driver family: {} · No Vulkan ICD JSON files detected.",
                        gd.driver_family
                    ),
                )
            } else {
                (
                    CheckSeverity::Pass,
                    format!(
                        "Driver family: {} · {} Vulkan ICD(s) · VA-API {} · NVDEC {}",
                        gd.driver_family,
                        gd.vulkan_icds.len(),
                        if gd.vaapi_ready { "Ready" } else { "No" },
                        if gd.nvdec_ready { "Ready" } else { "No" }
                    ),
                )
            }
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 1,
        category: "Graphics",
        title: "GPU Driver, Decode, Vulkan & Environment",
        severity: g_sev,
        detail: g_det,
        action: Some((HitId::ScanGpu, "Re-scan", BtnKind::Secondary)),
    });

    // 3: GPU VRAM Health
    let (v_sev, v_det) = match &data.gpu_display {
        None => (
            CheckSeverity::Info,
            "Scanning kernel DRM logs and GPU VRAM RAS counters…".to_string(),
        ),
        Some(gd) => {
            if !gd.vram.ok {
                (
                    CheckSeverity::Fail,
                    gd.vram
                        .errors
                        .iter()
                        .take(2)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" · "),
                )
            } else {
                (
                    CheckSeverity::Pass,
                    format!(
                        "{} GPU adapter(s) scanned · No Xid, RAS, or GPU hang errors detected.",
                        gd.vram.cards.len()
                    ),
                )
            }
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 1,
        category: "VRAM",
        title: "2-Tier GPU VRAM Health & Memory Test",
        severity: v_sev,
        detail: v_det,
        action: Some((HitId::RunVramTest, "VRAM Test", BtnKind::Secondary)),
    });

    // 4: Live Display Link, DSC & Cable Health
    let (d_sev, d_det) = match &data.gpu_display {
        None => (
            CheckSeverity::Info,
            "Reading EDID, SCDC, and DPCD display link telemetry…".to_string(),
        ),
        Some(gd) => {
            let n_conn = gd.display_links.connectors.len();
            if gd.display_links.any_cable_errors {
                (
                    CheckSeverity::Warn,
                    format!(
                        "{n_conn} connected output(s) · HDMI CED or DisplayPort symbol errors detected."
                    ),
                )
            } else if gd.display_links.any_dsc {
                (
                    CheckSeverity::Info,
                    format!(
                        "{n_conn} connected output(s) · DSC compression active · Cable health OK."
                    ),
                )
            } else {
                (
                    CheckSeverity::Pass,
                    format!("{n_conn} connected output(s) · Clean uncompressed link, 0 errors."),
                )
            }
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 1,
        category: "Display",
        title: "Display Link & Cable Health",
        severity: d_sev,
        detail: d_det,
        action: None,
    });

    // 5: Audio Stack
    let (a_sev, a_det) = match &data.audio_net {
        None => (
            CheckSeverity::Info,
            "Checking PipeWire, WirePlumber, and default audio sink…".to_string(),
        ),
        Some(an) => {
            if an.audio.dummy_output {
                (
                    CheckSeverity::Fail,
                    "Default sink is Dummy Output (auto_null) — no real sound device active."
                        .to_string(),
                )
            } else if !an.audio.ok {
                (CheckSeverity::Warn, an.audio.issues.join(" "))
            } else {
                (
                    CheckSeverity::Pass,
                    format!(
                        "Default sink: {} · PipeWire & WirePlumber healthy.",
                        an.audio.default_sink
                    ),
                )
            }
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 2,
        category: "Audio",
        title: "Audio Stack (PipeWire & WirePlumber)",
        severity: a_sev,
        detail: a_det,
        action: Some((HitId::RestartAudio, "Restart Audio", BtnKind::Secondary)),
    });

    // 6: Bluetooth Radio
    let (bt_sev, bt_det) = match &data.audio_net {
        None => (
            CheckSeverity::Info,
            "Inspecting kernel journal for USB Bluetooth firmware lockups…".to_string(),
        ),
        Some(an) => {
            if an.bluetooth.lockup_detected {
                (
                    CheckSeverity::Fail,
                    "Bluetooth firmware download lockup (-19) detected — cold power-off required."
                        .to_string(),
                )
            } else if !an.bluetooth.ok {
                (CheckSeverity::Warn, an.bluetooth.issues.join(" "))
            } else {
                (
                    CheckSeverity::Pass,
                    "No Bluetooth firmware download or USB radio lockups detected.".to_string(),
                )
            }
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 2,
        category: "Bluetooth",
        title: "Bluetooth Controller (Firmware & USB Radio)",
        severity: bt_sev,
        detail: bt_det,
        action: None,
    });

    // 7: Network Troubleshooter
    let (n_sev, n_det) = match &data.audio_net {
        None => (
            CheckSeverity::Info,
            "Checking network interfaces, gateway route, and DNS resolvers…".to_string(),
        ),
        Some(an) => {
            if !an.network.link_ok || !an.network.router_ok || !an.network.dns_ok {
                (CheckSeverity::Fail, an.network.issues.join(" "))
            } else if an.network.stuck_vpn_dns || !an.network.ok {
                (CheckSeverity::Warn, an.network.issues.join(" "))
            } else {
                (
                    CheckSeverity::Pass,
                    format!(
                        "Link up · Gateway {} · {} DNS server(s) · {}",
                        an.network.gateway_iface.as_deref().unwrap_or("active"),
                        an.network.nameservers.len(),
                        an.network.internet_status
                    ),
                )
            }
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 2,
        category: "Network",
        title: "Network Troubleshooter (Link, Router & DNS)",
        severity: n_sev,
        detail: n_det,
        action: Some((HitId::FlushDns, "Flush DNS", BtnKind::Secondary)),
    });

    // 8: Storage, Drives & Packages
    let (st_sev, st_det, st_act) = match &data.storage_mem {
        None => (
            CheckSeverity::Info,
            "Checking disk space, SSD TRIM, mounted drives, and system packages…".to_string(),
            Some((HitId::ScanStorageSmart, "Check SMART", BtnKind::Secondary)),
        ),
        Some(sm) => {
            let crit_root = sm
                .storage
                .root
                .as_ref()
                .map(|r| r.used_pct >= 92.0 || r.free_mb < 1024)
                .unwrap_or(false);
            let crit_efi = sm
                .storage
                .efi
                .as_ref()
                .map(|e| e.used_pct >= 90.0 || e.free_mb < 25)
                .unwrap_or(false);
            let smart_fail = sm.storage.smart.iter().any(|s| !s.healthy);
            let sev = if crit_root || crit_efi || !sm.packages.ok || smart_fail {
                CheckSeverity::Fail
            } else if !sm.storage.ok {
                CheckSeverity::Warn
            } else {
                CheckSeverity::Pass
            };
            let mut notes = sm.storage.issues.clone();
            notes.extend(sm.packages.issues.clone());
            let det = if !notes.is_empty() {
                notes.join(" ")
            } else {
                let root_s = sm
                    .storage
                    .root
                    .as_ref()
                    .map(|r| format!("{:.1} GB free ({:.1}% used)", r.free_gb, r.used_pct))
                    .unwrap_or_else(|| "root OK".into());
                format!(
                    "Root: {root_s} · TRIM: {} · Packages OK.",
                    sm.storage.trim_timer
                )
            };
            let act = if !sm.packages.ok {
                Some((HitId::RepairPackages, "Repair Packages", BtnKind::Secondary))
            } else {
                Some((HitId::ScanStorageSmart, "Check SMART", BtnKind::Secondary))
            };
            (sev, det, act)
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 3,
        category: "Storage",
        title: "Storage, Drives & Packages",
        severity: st_sev,
        detail: st_det,
        action: st_act,
    });

    // 9: System Memory Health & Live Test
    let (r_sev, r_det) = match &data.storage_mem {
        None => (
            CheckSeverity::Info,
            "Checking hardware memory error logs, out-of-memory events, and installed DIMMs…"
                .to_string(),
        ),
        Some(sm) => {
            if !sm.ram.ok {
                (CheckSeverity::Fail, sm.ram.issues.join(" "))
            } else if !sm.ram.issues.is_empty() {
                (CheckSeverity::Warn, sm.ram.issues.join(" "))
            } else {
                let avail = sm
                    .ram
                    .available_mb
                    .map(|v| format!("{v} MB"))
                    .unwrap_or_else(|| "Unknown".into());
                (
                    CheckSeverity::Pass,
                    format!(
                        "{} MB total ({avail} free) · 0 hardware memory errors · 0 out-of-memory kills.",
                        sm.ram.total_mb
                    ),
                )
            }
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 3,
        category: "Memory",
        title: "System Memory Health & Live Test",
        severity: r_sev,
        detail: r_det,
        action: Some((HitId::StartRamTest, "Quick RAM Test", BtnKind::Secondary)),
    });

    // 10: Shell Integrity & Background Services
    let (sh_sev, sh_det, sh_act) = match &data.shell {
        None => (
            CheckSeverity::Info,
            "Checking NFUA shell health and background services…".to_string(),
            Some((HitId::RunDoctor, "Run Doctor", BtnKind::Secondary)),
        ),
        Some(sh) => {
            let has_failed_units = !sh.failed_units.user.is_empty()
                || !sh.failed_units.system.is_empty()
                || !sh.doctor.stopped_residents.is_empty();
            let sev = if has_failed_units {
                CheckSeverity::Fail
            } else if !sh.doctor.ok || !sh.crashes.is_empty() {
                CheckSeverity::Warn
            } else {
                CheckSeverity::Pass
            };
            let det = format!(
                "{} · Failed units: {} user / {} system · {} recent crash log(s).",
                sh.doctor.summary,
                sh.failed_units.user.len(),
                sh.failed_units.system.len(),
                sh.crashes.len()
            );
            let act = if !sh.failed_units.user.is_empty() || !sh.doctor.stopped_residents.is_empty()
            {
                Some((
                    HitId::RestartShellSvc,
                    "Restart Service",
                    BtnKind::Secondary,
                ))
            } else {
                Some((HitId::RunDoctor, "Run Doctor", BtnKind::Secondary))
            };
            (sev, det, act)
        }
    };
    items.push(DiagnosticItem {
        tab_idx: 4,
        category: "Shell",
        title: "Shell Integrity & Failed Systemd Units",
        severity: sh_sev,
        detail: sh_det,
        action: sh_act,
    });

    // 11: EAC v2 readiness. Never worse than Warn: the PC is healthy without these gates.
    let (e_sev, e_det) = match &data.eac {
        None => (
            CheckSeverity::Info,
            "Checking Secure Boot, TPM, kernel lockdown, IOMMU, kexec, and boot parameters…".to_string(),
        ),
        Some(e) if e.ready => (CheckSeverity::Pass, e.summary.clone()),
        Some(e) => {
            let names: Vec<&str> = e.gates.iter().filter(|g| !g.ok()).map(|g| g.title).collect();
            (
                CheckSeverity::Warn,
                format!("{}: {}.", e.summary, names.join(", ")),
            )
        }
    };
    let e_act = match &data.eac {
        Some(e) if e.fix_command().is_some() => {
            (HitId::CopyEacFix, "Copy Fix Command", BtnKind::Secondary)
        }
        _ => (HitId::ScanProcs, "Re-check", BtnKind::Secondary),
    };
    items.push(DiagnosticItem {
        tab_idx: 0,
        category: "Anti-Cheat",
        title: eac::TITLE,
        severity: e_sev,
        detail: e_det,
        action: Some(e_act),
    });

    items
}

fn summarize_health(items: &[DiagnosticItem], scans_inflight: usize, has_any: bool) -> HealthSummary {
    let total = items.len();
    let passed = items
        .iter()
        .filter(|it| it.severity == CheckSeverity::Pass)
        .count();
    let warnings = items
        .iter()
        .filter(|it| it.severity == CheckSeverity::Warn)
        .count();
    let errors = items
        .iter()
        .filter(|it| it.severity == CheckSeverity::Fail)
        .count();
    let score = (100i32 - (errors as i32) * 22 - (warnings as i32) * 8).clamp(0, 100) as u32;
    let scanning = scans_inflight > 0 && !has_any;
    let overall = if scanning {
        CheckSeverity::Info
    } else if errors > 0 {
        CheckSeverity::Fail
    } else if warnings > 0 {
        CheckSeverity::Warn
    } else {
        CheckSeverity::Pass
    };
    HealthSummary {
        total,
        passed,
        warnings,
        errors,
        score,
        overall,
        scanning,
    }
}

fn tab_severity(items: &[DiagnosticItem], tab_idx: usize) -> CheckSeverity {
    let mut worst = CheckSeverity::Pass;
    let mut saw_any = false;
    let mut all_info = true;
    for it in items.iter().filter(|i| i.tab_idx == tab_idx) {
        saw_any = true;
        if it.severity != CheckSeverity::Info {
            all_info = false;
        }
        match it.severity {
            CheckSeverity::Fail => return CheckSeverity::Fail,
            CheckSeverity::Warn => worst = CheckSeverity::Warn,
            CheckSeverity::Pass | CheckSeverity::Info => {}
        }
    }
    if !saw_any || (worst == CheckSeverity::Pass && all_info) {
        CheckSeverity::Info
    } else {
        worst
    }
}

fn filter_matches(sev: CheckSeverity, mode: FilterMode) -> bool {
    match mode {
        FilterMode::All => true,
        FilterMode::Issues => sev == CheckSeverity::Fail,
        FilterMode::Warnings => sev == CheckSeverity::Warn,
        FilterMode::Passed => sev == CheckSeverity::Pass,
    }
}

fn local_hms_now() -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = ts as libc::time_t;
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

// ---------------------------------------------------------------------------
// Geometry, Anti-Aliased Vector & Ring Drawing Helpers on ShmSurface
// ---------------------------------------------------------------------------

fn px_i(logical: i32, scale: f32) -> i32 {
    if logical <= 0 {
        0
    } else {
        ((logical as f32) * scale).round().max(1.0) as i32
    }
}

#[inline]
fn blend_px_f(buf: &mut [u8], idx: usize, col: Rgb, alpha: f32) {
    if alpha <= 0.001 || idx + 3 >= buf.len() {
        return;
    }
    if alpha >= 0.999 {
        buf[idx] = col.2;
        buf[idx + 1] = col.1;
        buf[idx + 2] = col.0;
        buf[idx + 3] = 255;
        return;
    }
    let inv = 1.0 - alpha;
    buf[idx] = ((buf[idx] as f32) * inv + (col.2 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 1] = ((buf[idx + 1] as f32) * inv + (col.1 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 2] = ((buf[idx + 2] as f32) * inv + (col.0 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 3] = 255;
}

fn push_clipped_hit(
    hits: &mut Vec<HitZone>,
    id: HitId,
    rect: Rect,
    enabled: bool,
    clip_y0: i32,
    clip_y1: i32,
) {
    let y0 = rect.y.max(clip_y0);
    let y1 = (rect.y + rect.h).min(clip_y1);
    if y1 > y0 && rect.w > 0 {
        hits.push(HitZone {
            id,
            rect: Rect::new(rect.x, y0, rect.w, y1 - y0),
            enabled,
        });
    }
}

fn draw_line_aa(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    rgb: Rgb,
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as i32;
    let rad = (thickness * 0.5).max(0.5);
    let r_i = rad.ceil() as i32;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let px = (x0 + dx * t).round() as i32;
        let py = (y0 + dy * t).round() as i32;
        surf.fill_rect(px - r_i / 2, py - r_i / 2, r_i.max(1), r_i.max(1), rgb);
    }
}

/// Anti-aliased circular health score gauge with rounded arc endcaps and centered numeric score.
#[allow(clippy::too_many_arguments)]
fn draw_score_ring(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    cx: i32,
    cy: i32,
    radius: i32,
    thickness: i32,
    frac: f32,
    track_col: Rgb,
    arc_col: Rgb,
    inner_col: Rgb,
    score_text: &str,
    sub_text: &str,
    text_col: Rgb,
    muted_col: Rgb,
    scale: f32,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let r_out = radius.max(8) as f32;
    let t = (thickness.max(2) as f32).min(r_out - 2.0);
    let r_in = (r_out - t).max(1.0);
    let x0 = (cx - radius - 2).max(0);
    let x1 = (cx + radius + 3).min(sw);
    let y0 = (cy - radius - 2).max(0);
    let y1 = (cy + radius + 3).min(sh);

    if x0 < x1 && y0 < y1 {
        let clamped = frac.clamp(0.0, 1.0);
        let sweep = clamped * std::f32::consts::TAU;
        let mid_r = (r_out + r_in) * 0.5;
        let cap_r = t * 0.5;
        let cap1_x = 0.0f32;
        let cap1_y = -mid_r;
        let cap2_x = mid_r * sweep.sin();
        let cap2_y = -mid_r * sweep.cos();
        let buf = surf.pixels_mut();
        for py in y0..y1 {
            let dy = (py as f32 + 0.5) - (cy as f32);
            let row_off = (py as usize) * (sw as usize) * 4;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5) - (cx as f32);
                let d = (dx * dx + dy * dy).sqrt();
                if d > r_out + 1.5 {
                    continue;
                }
                let off = row_off + (px as usize) * 4;
                let inner_cov = (r_in - 1.0 - d).clamp(0.0, 1.0);
                if inner_cov > 0.001 {
                    blend_px_f(buf, off, inner_col, inner_cov);
                }
                let ring_cov = (r_out + 0.5 - d)
                    .clamp(0.0, 1.0)
                    .min((d - (r_in - 0.5)).clamp(0.0, 1.0));
                if ring_cov > 0.001 {
                    blend_px_f(buf, off, track_col, ring_cov);
                }
                if clamped > 0.001 {
                    let arc_cov = if clamped >= 0.999 {
                        ring_cov
                    } else {
                        let mut ang = dx.atan2(-dy);
                        if ang < 0.0 {
                            ang += std::f32::consts::TAU;
                        }
                        let body_cov = if ang <= sweep { ring_cov } else { 0.0 };
                        let d1 = ((dx - cap1_x).powi(2) + (dy - cap1_y).powi(2)).sqrt();
                        let d2 = ((dx - cap2_x).powi(2) + (dy - cap2_y).powi(2)).sqrt();
                        let cap_cov = (cap_r + 0.5 - d1.min(d2)).clamp(0.0, 1.0);
                        body_cov.max(cap_cov)
                    };
                    if arc_cov > 0.001 {
                        blend_px_f(buf, off, arc_col, arc_cov);
                    }
                }
            }
        }
    }

    let m_score = text.layout_line(score_text, 17.5, scale, FontRole::UiBold);
    let m_sub = text.layout_line(sub_text, 8.5, scale, FontRole::UiBold);
    let gap_y = px_i(3, scale);
    let total_h = m_score.ascent_phys + gap_y + m_sub.ascent_phys;
    let y_score = cy - total_h / 2 + m_score.ascent_phys;
    let y_sub = y_score + gap_y + m_sub.ascent_phys;
    surf.draw_text(
        text,
        cx - m_score.width_phys / 2,
        y_score,
        cx + radius,
        score_text,
        17.5,
        scale,
        FontRole::UiBold,
        text_col,
    );
    surf.draw_text(
        text,
        cx - m_sub.width_phys / 2,
        y_sub,
        cx + radius,
        sub_text,
        8.5,
        scale,
        FontRole::UiBold,
        muted_col,
    );
}

/// Crisp brand shield + ECG icon matching `assets/nfua-syscheck.svg`.
fn draw_brand_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, tok: &ModernTokens) {
    let r = (size as f32 * 52.0 / 256.0).round() as i32;
    let bt = (size as f32 * 7.0 / 256.0).round().max(1.0) as i32;
    let bg = if tok.is_light {
        (0x14, 0x1a, 0x26)
    } else {
        tok.card2
    };
    let bdr = if tok.is_light {
        (0x28, 0x35, 0x4c)
    } else {
        tok.border_strong
    };
    fill_rounded_rect(surf, x, y, size, size, r, bg);
    stroke_rounded_rect(surf, x, y, size, size, r, bt, bdr);
    let sc = size as f32 / 256.0;
    let st = (sc * 9.0).max(1.5);
    let blue = (0x38, 0xbd, 0xf8);
    let mint = (0x22, 0xc5, 0x5e);
    let sx = |v: f32| x as f32 + v * sc;
    let sy = |v: f32| y as f32 + v * sc;
    // Shield outline
    draw_line_aa(surf, sx(128.0), sy(42.0), sx(194.0), sy(68.0), st, blue);
    draw_line_aa(surf, sx(194.0), sy(68.0), sx(194.0), sy(126.0), st, blue);
    draw_line_aa(surf, sx(194.0), sy(126.0), sx(172.0), sy(182.0), st, blue);
    draw_line_aa(surf, sx(172.0), sy(182.0), sx(128.0), sy(216.0), st, blue);
    draw_line_aa(surf, sx(128.0), sy(216.0), sx(84.0), sy(182.0), st, blue);
    draw_line_aa(surf, sx(84.0), sy(182.0), sx(62.0), sy(126.0), st, blue);
    draw_line_aa(surf, sx(62.0), sy(126.0), sx(62.0), sy(68.0), st, blue);
    draw_line_aa(surf, sx(62.0), sy(68.0), sx(128.0), sy(42.0), st, blue);
    // ECG polyline
    let pts = [
        (78.0, 130.0),
        (100.0, 130.0),
        (114.0, 96.0),
        (130.0, 156.0),
        (146.0, 112.0),
        (158.0, 130.0),
        (178.0, 130.0),
    ];
    let pulse_t = (sc * 10.5).max(1.5);
    for w in pts.windows(2) {
        draw_line_aa(
            surf,
            sx(w[0].0),
            sy(w[0].1),
            sx(w[1].0),
            sy(w[1].1),
            pulse_t,
            mint,
        );
    }
}

/// Draw tinted sidebar category icon (slot PNG/SVG if resolved, else crisp monochrome vector).
fn draw_nav_icon(
    surf: &mut ShmSurface,
    icons: &mut IconLoader,
    tab_idx: usize,
    x: i32,
    y: i32,
    size: i32,
    color: Rgb,
) {
    if let Some(ic) = icons.load(TAB_SLOTS[tab_idx], size.max(12) as u32) {
        let mut tinted = IconPixmap {
            w: ic.w,
            h: ic.h,
            rgba: ic.rgba.clone(),
        };
        for px in tinted.rgba.as_chunks_mut::<4>().0 {
            if px[3] > 0 {
                px[0] = color.0;
                px[1] = color.1;
                px[2] = color.2;
            }
        }
        surf.blit_icon(x, y, &tinted);
        return;
    }

    let s = size as f32;
    let st = (s / 10.0).max(1.5);
    let gx = |u: f32| x as f32 + u * s;
    let gy = |v: f32| y as f32 + v * s;
    match tab_idx {
        0 => {
            let pts = [
                (0.08, 0.52),
                (0.28, 0.52),
                (0.40, 0.22),
                (0.55, 0.80),
                (0.68, 0.36),
                (0.78, 0.52),
                (0.92, 0.52),
            ];
            for w in pts.windows(2) {
                draw_line_aa(surf, gx(w[0].0), gy(w[0].1), gx(w[1].0), gy(w[1].1), st, color);
            }
        }
        1 => {
            let t = st.round().max(1.0) as i32;
            surf.stroke_rect(
                gx(0.10) as i32,
                gy(0.16) as i32,
                (s * 0.80) as i32,
                (s * 0.54) as i32,
                t,
                color,
            );
            surf.fill_rect(
                gx(0.46) as i32,
                gy(0.70) as i32,
                t,
                (s * 0.14) as i32,
                color,
            );
            surf.fill_rect(
                gx(0.30) as i32,
                gy(0.84) as i32,
                (s * 0.40) as i32,
                t,
                color,
            );
        }
        2 => {
            for rad in [0.16f32, 0.32, 0.46] {
                let mut prev = None;
                for deg in (-135..=-45).step_by(10) {
                    let a = (deg as f32).to_radians();
                    let px = gx(0.50 + rad * a.cos());
                    let py = gy(0.78 + rad * a.sin());
                    if let Some((lx, ly)) = prev {
                        draw_line_aa(surf, lx, ly, px, py, st, color);
                    }
                    prev = Some((px, py));
                }
            }
            let d = (s * 0.12).max(2.0) as i32;
            surf.fill_rect(
                gx(0.50) as i32 - d / 2,
                gy(0.78) as i32 - d / 2,
                d,
                d,
                color,
            );
        }
        3 => {
            let t = st.round().max(1.0) as i32;
            surf.stroke_rect(
                gx(0.14) as i32,
                gy(0.16) as i32,
                (s * 0.72) as i32,
                (s * 0.20) as i32,
                t,
                color,
            );
            surf.stroke_rect(
                gx(0.18) as i32,
                gy(0.36) as i32,
                (s * 0.64) as i32,
                (s * 0.48) as i32,
                t,
                color,
            );
            surf.fill_rect(
                gx(0.38) as i32,
                gy(0.54) as i32,
                (s * 0.24) as i32,
                t,
                color,
            );
        }
        STRESS_TAB => stress_ui::draw_mode_glyph(surf, 3, x, y, size, color),
        CHECKUP_TAB => checkup_ui::draw_glyph(surf, x, y, size, color),
        _ => {
            let pts = [
                (0.50, 0.10),
                (0.84, 0.24),
                (0.84, 0.54),
                (0.72, 0.78),
                (0.50, 0.90),
                (0.28, 0.78),
                (0.16, 0.54),
                (0.16, 0.24),
                (0.50, 0.10),
            ];
            for w in pts.windows(2) {
                draw_line_aa(surf, gx(w[0].0), gy(w[0].1), gx(w[1].0), gy(w[1].1), st, color);
            }
        }
    }
}

/// Word-wrap text into lines that fit inside `max_w_phys` physical pixels.
fn wrap_text(
    text_engine: &mut TextEngine,
    text: &str,
    max_w_phys: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let max_w = max_w_phys.max(24);
    let mut out = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            let w = text_engine
                .layout_line(&cand, logical_px, scale, role)
                .width_phys;
            if w <= max_w {
                cur = cand;
            } else if cur.is_empty() {
                let mut piece = String::new();
                for ch in word.chars() {
                    piece.push(ch);
                    if text_engine
                        .layout_line(&piece, logical_px, scale, role)
                        .width_phys
                        > max_w
                        && piece.len() > ch.len_utf8()
                    {
                        piece.pop();
                        out.push(piece);
                        piece = ch.to_string();
                    }
                }
                cur = piece;
            } else {
                out.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Crisp notice/info modal reusing `nfua-common-rs` ShmSurface & zero-flicker dialogs style.
#[allow(clippy::too_many_arguments)]
fn show_info_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent_win: u32,
    text_engine: &mut TextEngine,
    scale: f32,
    light: bool,
    heading: &str,
    body: &str,
    repaint_parent: &mut dyn FnMut(),
) {
    let _ = dialogs::show_confirm_dialog(
        conn,
        screen_num,
        parent_win,
        text_engine,
        scale,
        light,
        &ConfirmOpts {
            title: crate::i18n::tr(DISPLAY_NAME),
            heading,
            body,
            confirm_label: crate::i18n::tr("OK"),
            cancel_label: crate::i18n::tr("Close"),
            danger: false,
        },
        repaint_parent,
    );
}

fn pick_save_report_path() -> Option<PathBuf> {
    if let Ok(over) = env::var("NFUA_SYSCHECK_SAVE_PATH") {
        if !over.is_empty() {
            return Some(PathBuf::from(over));
        }
    }
    let title_arg = format!("--title={}", crate::i18n::tr("Save Support Report"));
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--save",
            "--confirm-overwrite",
            &title_arg,
            "--filename=nfua-syscheck-report.txt",
        ])
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(PathBuf::from(s));
            }
        }
        return None;
    }
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    Some(PathBuf::from(home).join("nfua-syscheck-report.txt"))
}

struct AppState {
    active_tab: usize,
    filter_mode: FilterMode,
    last_scan_time: Option<String>,
    cfg: Map<String, Value>,
    data: FullReportData,
    gate_reason: Option<String>,
    tab_gen: [u64; 5],
    esports_gen: u64,
    scans_inflight: usize,
    selected_proc_row: Option<usize>,
    proc_items: Vec<ProcFinding>,
    proc_summary: String,
    hw_rows: Vec<[String; 4]>,
    eac_open: [bool; eac::GATE_COUNT],
    gpu_info_text: String,
    vram_text: String,
    vram_res: Option<gpu_display::QuickVramTestResult>,
    vram_test_text: String,
    vram_running: bool,
    action_inflight: bool,
    disp_rows: Vec<[String; 5]>,
    audio_text: String,
    bt_text: String,
    net_text: String,
    storage_text: String,
    ram_text: String,
    ram_res: Option<storage_mem::QuickRamTestResult>,
    ram_test_text: String,
    ram_running: bool,
    ram_prog_cur: usize,
    ram_prog_max: usize,
    ram_cancel: Arc<AtomicBool>,
    shell_text: String,
    doctor_log: Vec<String>,
    history_text: String,
    watchdog_combo_open: bool,
    scroll_y: [i32; TABS.len()],
    filtered_scroll_y: i32,
    content_h: i32,
    viewport_y0: i32,
    viewport_h: i32,
    page_sb: Option<VScrollbar>,
    sb_drag: Option<i32>,
    hover_hit: Option<HitId>,
    pressed_hit: Option<HitId>,
    hits: Vec<HitZone>,
    combo_rect: Rect,
    closing: bool,
    stress: stress_ui::StressUi,
    checkup: checkup_ui::CheckupUi,
}

impl AppState {
    fn new(initial_tab: usize) -> Self {
        let cfg = settings::load();
        let mut s = Self {
            active_tab: initial_tab.min(TABS.len() - 1),
            filter_mode: FilterMode::All,
            last_scan_time: None,
            cfg,
            data: FullReportData::default(),
            gate_reason: safety::gate(false),
            tab_gen: [0; 5],
            esports_gen: 0,
            scans_inflight: 0,
            selected_proc_row: None,
            proc_items: Vec::new(),
            proc_summary: crate::i18n::tr(
                "Click Scan Processes to inspect hidden GPU handles, Wine/Proton orphans, and wakeups.",
            )
            .into(),
            hw_rows: Vec::new(),
            eac_open: [true; eac::GATE_COUNT],
            gpu_info_text: String::new(),
            vram_text: String::new(),
            vram_res: None,
            vram_test_text: crate::i18n::tr("On-demand pattern check has not been run yet.").into(),
            vram_running: false,
            action_inflight: false,
            disp_rows: Vec::new(),
            audio_text: String::new(),
            bt_text: String::new(),
            net_text: String::new(),
            storage_text: String::new(),
            ram_text: String::new(),
            ram_res: None,
            ram_test_text: crate::i18n::tr("Live RAM pattern test has not been run yet.").into(),
            ram_running: false,
            ram_prog_cur: 0,
            ram_prog_max: 5,
            ram_cancel: Arc::new(AtomicBool::new(false)),
            shell_text: String::new(),
            doctor_log: Vec::new(),
            history_text: crate::i18n::tr("Recent watchdog/cleanup history: none yet.").into(),
            watchdog_combo_open: false,
            scroll_y: [0; TABS.len()],
            filtered_scroll_y: 0,
            content_h: 0,
            viewport_y0: 0,
            viewport_h: 0,
            page_sb: None,
            sb_drag: None,
            hover_hit: None,
            pressed_hit: None,
            hits: Vec::new(),
            combo_rect: Rect::default(),
            closing: false,
            stress: stress_ui::StressUi::new(safety::gate(false).is_some()),
            checkup: checkup_ui::CheckupUi::new(safety::gate(false).is_some()),
        };
        s.refresh_history_label();
        s
    }

    fn current_scroll(&self) -> i32 {
        if self.filter_mode == FilterMode::All {
            self.scroll_y[self.active_tab].max(0)
        } else {
            self.filtered_scroll_y.max(0)
        }
    }

    fn set_current_scroll(&mut self, val: i32) {
        let clamped = val.max(0);
        if self.filter_mode == FilterMode::All {
            self.scroll_y[self.active_tab] = clamped;
        } else {
            self.filtered_scroll_y = clamped;
        }
    }

    /// Switch tabs; leaving the Stress tab stops a running test (its threads are joined on
    /// the supervisor's final tick).
    fn set_tab(&mut self, idx: usize) {
        let idx = idx.min(TABS.len() - 1);
        if idx != STRESS_TAB && self.stress.running() {
            self.stress
                .request_stop("Stopped: left the Stress & Stability tab");
        }
        if idx != CHECKUP_TAB && self.checkup.running() {
            self.checkup.request_stop();
        }
        self.active_tab = idx;
    }

    fn watchdog_enabled(&self) -> bool {
        self.cfg
            .get("watchdog_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn watchdog_mode(&self) -> &str {
        self.cfg
            .get("watchdog_mode")
            .and_then(Value::as_str)
            .unwrap_or("notify")
    }

    fn watchdog_hours(&self) -> i64 {
        self.cfg
            .get("watchdog_hours")
            .and_then(Value::as_i64)
            .unwrap_or(2)
    }

    fn effective_light(&self) -> bool {
        let setting = self
            .cfg
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("follow");
        match setting {
            "light" => true,
            "dark" => false,
            _ => theme::current_theme().mode(ThemeTarget::Apps) == ThemeMode::Light,
        }
    }

    fn refresh_history_label(&mut self) {
        let hist = settings::load_history(5);
        self.history_text = crate::i18n::format_history_ui(&hist);
    }

    fn retranslate_cached(&mut self) {
        if let Some(ref proc) = self.data.processes {
            self.proc_summary = crate::i18n::format_proc_summary_ui(proc);
        } else {
            self.proc_summary = crate::i18n::tr(
                "Click Scan Processes to inspect hidden GPU handles, Wine/Proton orphans, and wakeups.",
            )
            .into();
        }
        if let Some(ref hw) = self.data.hw_audit {
            self.hw_rows = crate::i18n::format_hw_rows_ui(hw);
        }
        if let Some(ref gd) = self.data.gpu_display {
            self.gpu_info_text = crate::i18n::format_gpu_info_ui(gd);
            self.vram_text = crate::i18n::format_vram_ui(gd);
            self.disp_rows = crate::i18n::format_disp_rows_ui(gd);
        } else if !self.gpu_info_text.is_empty() {
            self.gpu_info_text =
                crate::i18n::tr("Scanning graphics, display links, and VRAM health…").into();
        }
        if let Some(ref vr) = self.vram_res {
            self.vram_test_text = crate::i18n::format_vram_test_result_ui(vr);
        } else {
            self.vram_test_text =
                crate::i18n::tr("On-demand pattern check has not been run yet.").into();
        }
        if let Some(ref an) = self.data.audio_net {
            self.audio_text = crate::i18n::format_audio_ui(an);
            self.bt_text = crate::i18n::format_bt_ui(an);
            self.net_text = crate::i18n::format_net_ui(an);
        }
        if let Some(ref sm) = self.data.storage_mem {
            self.storage_text = crate::i18n::format_storage_ui(sm);
            self.ram_text = crate::i18n::format_ram_ui(sm);
        }
        if self.ram_running {
            self.ram_test_text =
                crate::i18n::tr("Running live RAM pattern test (preserving OS headroom)…").into();
        } else if let Some(ref rr) = self.ram_res {
            self.ram_test_text = crate::i18n::format_ram_test_result_ui(rr);
        } else {
            self.ram_test_text =
                crate::i18n::tr("Live RAM pattern test has not been run yet.").into();
        }
        if let Some(ref sh) = self.data.shell {
            self.shell_text = crate::i18n::format_shell_ui(sh);
        }
        self.refresh_history_label();
    }

    fn apply_tab1(&mut self, gen: u64, proc: ProcessScan, hw_aud: HwAuditScan, eac: EacScan) {
        self.scans_inflight = self.scans_inflight.saturating_sub(1);
        if gen != self.tab_gen[0] {
            return;
        }
        let mut items = proc.stuck_gpu.clone();
        items.extend(proc.orphans.clone());
        self.selected_proc_row = reselect_proc_row(&self.proc_items, self.selected_proc_row, &items);
        self.proc_items = items;
        self.proc_summary = crate::i18n::format_proc_summary_ui(&proc);
        self.hw_rows = crate::i18n::format_hw_rows_ui(&hw_aud);
        self.data.processes = Some(proc);
        self.data.hw_audit = Some(hw_aud);
        self.data.eac = Some(eac);
        self.last_scan_time = Some(local_hms_now());
    }

    fn apply_esports(&mut self, gen: u64, report: EsportsGradeReport) {
        self.scans_inflight = self.scans_inflight.saturating_sub(1);
        if gen != self.esports_gen {
            return;
        }
        self.data.esports_grade = Some(report);
        self.last_scan_time = Some(local_hms_now());
    }

    fn apply_tab2(&mut self, gen: u64, gd: GpuDisplayScan) {
        self.scans_inflight = self.scans_inflight.saturating_sub(1);
        if gen != self.tab_gen[1] {
            return;
        }
        self.gpu_info_text = crate::i18n::format_gpu_info_ui(&gd);
        self.vram_text = crate::i18n::format_vram_ui(&gd);
        self.disp_rows = crate::i18n::format_disp_rows_ui(&gd);
        self.data.gpu_display = Some(gd);
        self.last_scan_time = Some(local_hms_now());
    }

    fn apply_tab3(&mut self, gen: u64, an: AudioNetScan) {
        self.scans_inflight = self.scans_inflight.saturating_sub(1);
        if gen != self.tab_gen[2] {
            return;
        }
        self.audio_text = crate::i18n::format_audio_ui(&an);
        self.bt_text = crate::i18n::format_bt_ui(&an);
        self.net_text = crate::i18n::format_net_ui(&an);
        self.data.audio_net = Some(an);
        self.last_scan_time = Some(local_hms_now());
    }

    fn apply_tab4(&mut self, gen: u64, sm: StorageMemScan) {
        self.scans_inflight = self.scans_inflight.saturating_sub(1);
        if gen != self.tab_gen[3] {
            return;
        }
        self.storage_text = crate::i18n::format_storage_ui(&sm);
        self.ram_text = crate::i18n::format_ram_ui(&sm);
        self.data.storage_mem = Some(sm);
        self.last_scan_time = Some(local_hms_now());
    }

    fn apply_tab5(&mut self, gen: u64, sh: ShellScan) {
        self.scans_inflight = self.scans_inflight.saturating_sub(1);
        if gen != self.tab_gen[4] {
            return;
        }
        self.shell_text = crate::i18n::format_shell_ui(&sh);
        self.doctor_log = if sh.doctor.lines.is_empty() {
            vec![sh.doctor.summary.clone()]
        } else {
            sh.doctor.lines.clone()
        };
        self.refresh_history_label();
        self.data.shell = Some(sh);
        self.last_scan_time = Some(local_hms_now());
    }
}

/// Keep the selected process row on the same process after a rescan. Rows are matched by
/// PID and key, never by position: the list can reorder or shrink between scans, and a
/// stale index would aim "Close Cleanly" at a different process.
fn reselect_proc_row(
    old_items: &[ProcFinding],
    selected: Option<usize>,
    new_items: &[ProcFinding],
) -> Option<usize> {
    let prev = old_items.get(selected?)?;
    new_items
        .iter()
        .position(|it| it.pid == prev.pid && it.key == prev.key)
}

/// One keyboard page: the visible viewport minus a little overlap for context.
fn page_step(viewport_h: i32, scale: f32) -> i32 {
    (viewport_h - px_i(48, scale)).max(px_i(64, scale))
}

/// Set by SIGTERM / SIGINT / SIGHUP: the event loop exits cleanly (window geometry saved).
static SIG_STOP: AtomicBool = AtomicBool::new(false);
/// Write end of the signal self-pipe (-1 until created): wakes the blocking `poll(2)` so a
/// stop signal ends the app at once even with an infinite idle timeout.
static SIG_PIPE_W: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_sig_stop(_sig: libc::c_int) {
    SIG_STOP.store(true, Ordering::Relaxed);
    let fd = SIG_PIPE_W.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: `write(2)` is async-signal-safe; the pipe is non-blocking.
        unsafe {
            libc::write(fd, b"x".as_ptr().cast(), 1);
        }
    }
}

/// Non-blocking close-on-exec pipe `(read, write)`.
fn owned_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    // SAFETY: `pipe2` fills two new fds on success.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return None;
    }
    // SAFETY: both fds are freshly created and owned here.
    Some(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Fallback re-check period for theme / font / settings changes when inotify is unavailable.
const CFG_POLL_MS: u64 = 1000;

/// `poll(2)` timeout for the idle main loop: block forever when every wake source is an fd
/// (zero idle wakeups); otherwise wake for the screenshot deadline or the fallback config poll.
fn idle_poll_timeout(shot_mode: bool, have_watch: bool, have_sig_pipe: bool, since_cfg_ms: u64) -> i32 {
    if shot_mode {
        100
    } else if have_watch && have_sig_pipe {
        -1
    } else {
        CFG_POLL_MS.saturating_sub(since_cfg_ms).max(1) as i32
    }
}

/// Split the config files to hot-reload into those inotify can watch and whether every one of
/// them is covered. `FileWatcher` creates a missing parent folder, so a missing folder is only
/// created (mode 0700) when this session may write there; a read-only (gated) session leaves it
/// alone and keeps the fallback poll for that file instead.
fn split_watch_targets(
    targets: &[PathBuf],
    may_create: impl Fn(&Path) -> bool,
) -> (Vec<PathBuf>, bool) {
    let mut watched = Vec::new();
    let mut complete = true;
    for t in targets {
        let Some(parent) = t.parent() else {
            complete = false;
            continue;
        };
        let ready = parent.is_dir()
            || (may_create(t) && nfua_common_rs::paths::create_dir_0700(parent).is_ok());
        if ready {
            watched.push(t.clone());
        } else {
            complete = false;
        }
    }
    (watched, complete)
}

fn wake_pipe(fd: libc::c_int) {
    let b = [1u8];
    unsafe {
        let _ = libc::write(fd, b.as_ptr().cast(), 1);
    }
}

fn drain_pipe(fd: libc::c_int) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn launch_esports(state: &mut AppState, tx: &mpsc::Sender<WorkerMsg>, wake_fd: libc::c_int) {
    state.esports_gen += 1;
    let gen = state.esports_gen;
    state.scans_inflight += 1;
    let tx = tx.clone();
    std::thread::spawn(move || {
        let rep = esports_grade::audit_live();
        let _ = tx.send(WorkerMsg::Esports(gen, rep));
        wake_pipe(wake_fd);
    });
}

fn launch_tab1(state: &mut AppState, tx: &mpsc::Sender<WorkerMsg>, wake_fd: libc::c_int) {
    state.tab_gen[0] += 1;
    let gen = state.tab_gen[0];
    state.scans_inflight += 1;
    state.proc_summary = crate::i18n::tr("Scanning processes and gaming hardware…").into();
    let tx = tx.clone();
    std::thread::spawn(move || {
        let p = processes::scan();
        let h = hw_audit::scan();
        let e = eac::scan();
        let _ = tx.send(WorkerMsg::Tab1(gen, p, h, e));
        wake_pipe(wake_fd);
    });
}

fn launch_tab2(state: &mut AppState, tx: &mpsc::Sender<WorkerMsg>, wake_fd: libc::c_int) {
    state.tab_gen[1] += 1;
    let gen = state.tab_gen[1];
    state.scans_inflight += 1;
    if state.gpu_info_text.is_empty() {
        state.gpu_info_text =
            crate::i18n::tr("Scanning graphics, display links, and VRAM health…").into();
    }
    let tx = tx.clone();
    std::thread::spawn(move || {
        let gd = gpu_display::scan(true);
        let _ = tx.send(WorkerMsg::Tab2(gen, gd));
        wake_pipe(wake_fd);
    });
}

fn launch_tab3(
    state: &mut AppState,
    tx: &mpsc::Sender<WorkerMsg>,
    wake_fd: libc::c_int,
    probe_internet: bool,
) {
    state.tab_gen[2] += 1;
    let gen = state.tab_gen[2];
    state.scans_inflight += 1;
    if probe_internet {
        state.net_text =
            crate::i18n::tr("Testing link, gateway, DNS, and internet reachability…").into();
    } else if state.audio_text.is_empty() {
        state.audio_text = crate::i18n::tr("Scanning audio stack…").into();
        state.net_text = crate::i18n::tr("Scanning network configuration…").into();
    }
    let tx = tx.clone();
    std::thread::spawn(move || {
        let an = audio_net::scan(probe_internet);
        let _ = tx.send(WorkerMsg::Tab3(gen, an));
        wake_pipe(wake_fd);
    });
}

fn launch_tab4(
    state: &mut AppState,
    tx: &mpsc::Sender<WorkerMsg>,
    wake_fd: libc::c_int,
    run_smart: bool,
) {
    state.tab_gen[3] += 1;
    let gen = state.tab_gen[3];
    state.scans_inflight += 1;
    if run_smart || state.storage_text.is_empty() {
        state.storage_text =
            crate::i18n::tr("Scanning storage, SMART, and package health…").into();
    }
    let tx = tx.clone();
    std::thread::spawn(move || {
        let sm = storage_mem::scan(run_smart);
        let _ = tx.send(WorkerMsg::Tab4(gen, sm));
        wake_pipe(wake_fd);
    });
}

fn launch_tab5(state: &mut AppState, tx: &mpsc::Sender<WorkerMsg>, wake_fd: libc::c_int) {
    state.tab_gen[4] += 1;
    let gen = state.tab_gen[4];
    state.scans_inflight += 1;
    if state.shell_text.is_empty() {
        state.shell_text = crate::i18n::tr("Running shell integrity checks…").into();
    }
    let tx = tx.clone();
    std::thread::spawn(move || {
        let sh = shell_report::scan();
        let _ = tx.send(WorkerMsg::Tab5(gen, sh));
        wake_pipe(wake_fd);
    });
}

fn launch_all_scans(state: &mut AppState, tx: &mpsc::Sender<WorkerMsg>, wake_fd: libc::c_int) {
    launch_esports(state, tx, wake_fd);
    launch_tab1(state, tx, wake_fd);
    launch_tab2(state, tx, wake_fd);
    launch_tab3(state, tx, wake_fd, false);
    launch_tab4(state, tx, wake_fd, false);
    launch_tab5(state, tx, wake_fd);
}

// ---------------------------------------------------------------------------
// Modern C6 — Titanium Neon Controls & Layout Helpers
// ---------------------------------------------------------------------------

fn measure_btn_w(text: &mut TextEngine, label: &str, scale: f32, bold: bool) -> i32 {
    let role = if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let w = text.layout_line(label, 12.0, scale, role).width_phys;
    w + px_i(30, scale)
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    hits: &mut Vec<HitZone>,
    hover: Option<HitId>,
    id: HitId,
    label: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    kind: BtnKind,
    enabled: bool,
    clip_y0: i32,
    clip_y1: i32,
) {
    if y + h >= clip_y0 && y <= clip_y1 {
        let is_hover = enabled && hover == Some(id);
        let is_pressed = enabled && RENDER_PRESSED_HIT.with(|c| c.get()) == Some(id);
        let r = ModernTokens::radius_px(pal.tok.r_pill, w, h, scale);
        let bw = px_i(1, scale);
        let (bg, border, fg, role) = match kind {
            BtnKind::Primary => {
                if !enabled {
                    (
                        pal.tok.card2,
                        Some(pal.tok.border),
                        pal.text_disabled,
                        FontRole::UiBold,
                    )
                } else {
                    let bg = if is_pressed {
                        mix_rgb(pal.tok.accent, (0, 0, 0), 0.22)
                    } else if is_hover {
                        pal.accent_hover
                    } else {
                        pal.tok.accent
                    };
                    (bg, None, pal.tok.accent_ink, FontRole::UiBold)
                }
            }
            BtnKind::Secondary => {
                if !enabled {
                    (
                        pal.tok.card2,
                        Some(pal.tok.border),
                        pal.text_disabled,
                        FontRole::UiRegular,
                    )
                } else {
                    let bg = if is_pressed {
                        mix_rgb(pal.tok.card2, pal.tok.accent, 0.24)
                    } else if is_hover {
                        pal.tok.hover
                    } else {
                        pal.tok.card2
                    };
                    let bc = if is_pressed {
                        pal.tok.accent
                    } else if is_hover {
                        pal.tok.border_strong
                    } else {
                        pal.tok.border
                    };
                    (bg, Some(bc), pal.tok.text, FontRole::UiRegular)
                }
            }
            BtnKind::Danger => {
                if !enabled {
                    (
                        pal.tok.card2,
                        Some(pal.tok.border),
                        pal.text_disabled,
                        FontRole::UiBold,
                    )
                } else {
                    let bg = if is_pressed {
                        mix_rgb(
                            pal.tok.card,
                            pal.tok.danger,
                            if pal.tok.is_light { 0.28 } else { 0.44 },
                        )
                    } else if is_hover {
                        mix_rgb(
                            pal.tok.card,
                            pal.tok.danger,
                            if pal.tok.is_light { 0.16 } else { 0.28 },
                        )
                    } else {
                        pal.bad_bg
                    };
                    (bg, Some(pal.tok.danger), pal.bad_fg, FontRole::UiBold)
                }
            }
        };

        fill_rounded_rect(surf, x, y, w, h, r, bg);
        if let Some(bc) = border {
            stroke_rounded_rect(surf, x, y, w, h, r, bw, bc);
        }
        let lay = text.layout_line(label, 12.0, scale, role);
        let tx = x + (w - lay.width_phys).max(0) / 2;
        let ty = y + (h + lay.ascent_phys - lay.descent_phys) / 2;
        surf.draw_text(
            text,
            tx,
            ty,
            x + w - px_i(6, scale),
            label,
            12.0,
            scale,
            role,
            fg,
        );
    }
    push_clipped_hit(hits, id, Rect::new(x, y, w, h), enabled, clip_y0, clip_y1);
}

fn measure_status_badge_w(text: &mut TextEngine, sev: CheckSeverity, scale: f32) -> i32 {
    let lbl = match sev {
        CheckSeverity::Pass => crate::i18n::severity_badge("PASS"),
        CheckSeverity::Warn => crate::i18n::severity_badge("WARN"),
        CheckSeverity::Fail => crate::i18n::severity_badge("FAIL"),
        CheckSeverity::Info => crate::i18n::severity_badge("INFO"),
    };
    let lw = text.layout_line(lbl, 10.5, scale, FontRole::UiBold).width_phys;
    px_i(10, scale) + px_i(6, scale) + px_i(6, scale) + lw + px_i(10, scale)
}

#[allow(clippy::too_many_arguments)]
fn draw_status_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    sev: CheckSeverity,
) -> i32 {
    let (lbl, bg, bdr, fg, dot) = pal.badge_colors(sev);
    let bh = px_i(22, scale);
    let bw = measure_status_badge_w(text, sev, scale);
    let r = ModernTokens::radius_px(pal.tok.r_pill, bw, bh, scale);
    let px1 = px_i(1, scale);
    fill_rounded_rect(surf, x, y, bw, bh, r, bg);
    stroke_rounded_rect(surf, x, y, bw, bh, r, px1, bdr);
    let dot_d = px_i(6, scale);
    let dx = x + px_i(9, scale);
    let dy = y + (bh - dot_d) / 2;
    fill_rounded_rect(surf, dx, dy, dot_d, dot_d, dot_d / 2, dot);
    let met = text.layout_line(lbl, 10.5, scale, FontRole::UiBold);
    let ty = y + (bh + met.ascent_phys - met.descent_phys) / 2;
    surf.draw_text(
        text,
        dx + dot_d + px_i(6, scale),
        ty,
        x + bw - px_i(6, scale),
        lbl,
        10.5,
        scale,
        FontRole::UiBold,
        fg,
    );
    bw
}

fn measure_category_pill_w(text: &mut TextEngine, label: &str, scale: f32) -> i32 {
    let lw = text
        .layout_line(label, 10.5, scale, FontRole::UiRegular)
        .width_phys;
    lw + px_i(18, scale)
}

#[allow(clippy::too_many_arguments)]
fn draw_category_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    label: &str,
) -> i32 {
    let bh = px_i(22, scale);
    let bw = measure_category_pill_w(text, label, scale);
    let r = ModernTokens::radius_px(pal.tok.r_pill, bw, bh, scale);
    let px1 = px_i(1, scale);
    fill_rounded_rect(surf, x, y, bw, bh, r, pal.tok.card2);
    stroke_rounded_rect(surf, x, y, bw, bh, r, px1, pal.tok.border);
    let met = text.layout_line(label, 10.5, scale, FontRole::UiRegular);
    let ty = y + (bh + met.ascent_phys - met.descent_phys) / 2;
    surf.draw_text(
        text,
        x + px_i(9, scale),
        ty,
        x + bw - px_i(6, scale),
        label,
        10.5,
        scale,
        FontRole::UiRegular,
        pal.tok.muted,
    );
    bw
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped_block(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    content: &str,
    x: i32,
    y: i32,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
    clip_y0: i32,
    clip_y1: i32,
) -> i32 {
    let lines = wrap_text(text, content, max_w, logical_px, scale, role);
    let metrics = text.layout_line("Ag", logical_px, scale, role);
    let lh = (metrics.line_height_phys + px_i(3, scale))
        .max(px_i((logical_px * 1.35) as i32, scale));
    let mut cy = y;
    for ln in &lines {
        if cy + lh >= clip_y0 && cy <= clip_y1 && !ln.is_empty() {
            surf.draw_text(
                text,
                x,
                cy + metrics.ascent_phys,
                x + max_w,
                ln,
                logical_px,
                scale,
                role,
                color,
            );
        }
        cy += lh;
    }
    cy - y
}

fn measure_wrapped_height(
    text: &mut TextEngine,
    content: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    let lines = wrap_text(text, content, max_w, logical_px, scale, role);
    let metrics = text.layout_line("Ag", logical_px, scale, role);
    let lh = (metrics.line_height_phys + px_i(3, scale))
        .max(px_i((logical_px * 1.35) as i32, scale));
    (lines.len() as i32) * lh
}

/// Measure height of a card header containing `[Status Badge] Title` + optional right/wrapped action pills.
fn measure_card_header_h(
    text: &mut TextEngine,
    title: &str,
    sev: CheckSeverity,
    btns: &[CardBtn<'_>],
    inner_w: i32,
    scale: f32,
) -> i32 {
    let btn_h = px_i(30, scale);
    let badge_h = px_i(22, scale);
    let badge_w = measure_status_badge_w(text, sev, scale);
    let gap8 = px_i(8, scale);
    let gap10 = px_i(10, scale);
    let h2_h = text
        .layout_line("Ag", 14.0, scale, FontRole::UiBold)
        .line_height_phys
        + px_i(2, scale);
    let title_w = text
        .layout_line(title, 14.0, scale, FontRole::UiBold)
        .width_phys;

    let mut btns_w = 0i32;
    for (idx, b) in btns.iter().enumerate() {
        let bold = matches!(b.kind, BtnKind::Primary | BtnKind::Danger);
        btns_w += measure_btn_w(text, b.label, scale, bold);
        if idx > 0 {
            btns_w += gap8;
        }
    }

    if btns.is_empty() {
        let avail_t = (inner_w - badge_w - gap10).max(80);
        let th = measure_wrapped_height(text, title, avail_t, 14.0, scale, FontRole::UiBold);
        return badge_h.max(th).max(h2_h);
    }

    if badge_w + gap10 + title_w + gap10 + btns_w <= inner_w {
        btn_h.max(badge_h).max(h2_h)
    } else {
        let avail_t = (inner_w - badge_w - gap10).max(80);
        let th = measure_wrapped_height(text, title, avail_t, 14.0, scale, FontRole::UiBold);
        let row1_h = badge_h.max(th).max(h2_h);
        // Wrapped button row(s)
        let mut bx = 0i32;
        let mut rows = 1i32;
        for b in btns {
            let bold = matches!(b.kind, BtnKind::Primary | BtnKind::Danger);
            let bw = measure_btn_w(text, b.label, scale, bold);
            if bx > 0 && bx + bw > inner_w {
                rows += 1;
                bx = bw + gap8;
            } else {
                bx += bw + gap8;
            }
        }
        row1_h + gap8 + rows * btn_h + (rows - 1) * gap8
    }
}

/// Draw a responsive C6 card header with semantic pill badge, bold title, and inline full-pill actions.
#[allow(clippy::too_many_arguments)]
fn draw_card_header(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    hits: &mut Vec<HitZone>,
    hover: Option<HitId>,
    x: i32,
    y: i32,
    inner_w: i32,
    title: &str,
    sev: CheckSeverity,
    btns: &[CardBtn<'_>],
    clip_y0: i32,
    clip_y1: i32,
) -> i32 {
    let btn_h = px_i(30, scale);
    let badge_h = px_i(22, scale);
    let badge_w = measure_status_badge_w(text, sev, scale);
    let gap8 = px_i(8, scale);
    let gap10 = px_i(10, scale);
    let h2_met = text.layout_line("Ag", 14.0, scale, FontRole::UiBold);
    let h2_h = h2_met.line_height_phys + px_i(2, scale);
    let title_w = text
        .layout_line(title, 14.0, scale, FontRole::UiBold)
        .width_phys;

    let mut btn_ws = Vec::with_capacity(btns.len());
    let mut btns_w = 0i32;
    for (idx, b) in btns.iter().enumerate() {
        let bold = matches!(b.kind, BtnKind::Primary | BtnKind::Danger);
        let bw = measure_btn_w(text, b.label, scale, bold);
        btn_ws.push(bw);
        btns_w += bw;
        if idx > 0 {
            btns_w += gap8;
        }
    }

    let single_row = !btns.is_empty() && (badge_w + gap10 + title_w + gap10 + btns_w <= inner_w);
    if btns.is_empty() {
        let avail_t = (inner_w - badge_w - gap10).max(80);
        let th = measure_wrapped_height(text, title, avail_t, 14.0, scale, FontRole::UiBold);
        let row_h = badge_h.max(th).max(h2_h);
        if y + row_h >= clip_y0 && y <= clip_y1 {
            draw_status_badge(surf, text, pal, scale, x, y + (h2_h.max(badge_h) - badge_h) / 2, sev);
            draw_wrapped_block(
                surf,
                text,
                title,
                x + badge_w + gap10,
                y,
                avail_t,
                14.0,
                scale,
                FontRole::UiBold,
                pal.tok.text,
                clip_y0,
                clip_y1,
            );
        }
        return row_h;
    }

    if single_row {
        let row_h = btn_h.max(badge_h).max(h2_h);
        if y + row_h >= clip_y0 && y <= clip_y1 {
            draw_status_badge(surf, text, pal, scale, x, y + (row_h - badge_h) / 2, sev);
            surf.draw_text(
                text,
                x + badge_w + gap10,
                y + (row_h + h2_met.ascent_phys - h2_met.descent_phys) / 2,
                x + inner_w - btns_w - gap8,
                title,
                14.0,
                scale,
                FontRole::UiBold,
                pal.tok.text,
            );
        }
        let mut bx = x + inner_w - btns_w;
        for (b, &bw) in btns.iter().zip(btn_ws.iter()) {
            draw_pill_button(
                surf,
                text,
                pal,
                scale,
                hits,
                hover,
                b.id,
                b.label,
                bx,
                y + (row_h - btn_h) / 2,
                bw,
                btn_h,
                b.kind,
                b.enabled,
                clip_y0,
                clip_y1,
            );
            bx += bw + gap8;
        }
        return row_h;
    }

    // Two-row responsive header when narrow
    let avail_t = (inner_w - badge_w - gap10).max(80);
    let th = measure_wrapped_height(text, title, avail_t, 14.0, scale, FontRole::UiBold);
    let row1_h = badge_h.max(th).max(h2_h);
    if y + row1_h >= clip_y0 && y <= clip_y1 {
        draw_status_badge(surf, text, pal, scale, x, y + (h2_h.max(badge_h) - badge_h) / 2, sev);
        draw_wrapped_block(
            surf,
            text,
            title,
            x + badge_w + gap10,
            y,
            avail_t,
            14.0,
            scale,
            FontRole::UiBold,
            pal.tok.text,
            clip_y0,
            clip_y1,
        );
    }
    let mut bx = x;
    let mut by = y + row1_h + gap8;
    for (b, &bw) in btns.iter().zip(btn_ws.iter()) {
        if bx > x && bx + bw > x + inner_w {
            bx = x;
            by += btn_h + gap8;
        }
        draw_pill_button(
            surf,
            text,
            pal,
            scale,
            hits,
            hover,
            b.id,
            b.label,
            bx,
            by,
            bw,
            btn_h,
            b.kind,
            b.enabled,
            clip_y0,
            clip_y1,
        );
        bx += bw + gap8;
    }
    (by + btn_h) - y
}

/// Draw a responsive horizontal row of pill buttons (wraps automatically when narrow).
fn measure_btn_row_h(text: &mut TextEngine, btns: &[CardBtn<'_>], inner_w: i32, scale: f32) -> i32 {
    if btns.is_empty() {
        return 0;
    }
    let btn_h = px_i(30, scale);
    let gap8 = px_i(8, scale);
    let mut bx = 0i32;
    let mut rows = 1i32;
    for b in btns {
        let bold = matches!(b.kind, BtnKind::Primary | BtnKind::Danger);
        let bw = measure_btn_w(text, b.label, scale, bold);
        if bx > 0 && bx + bw > inner_w {
            rows += 1;
            bx = bw + gap8;
        } else {
            bx += bw + gap8;
        }
    }
    rows * btn_h + (rows - 1) * gap8
}

#[allow(clippy::too_many_arguments)]
fn draw_btn_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    hits: &mut Vec<HitZone>,
    hover: Option<HitId>,
    x: i32,
    y: i32,
    inner_w: i32,
    btns: &[CardBtn<'_>],
    clip_y0: i32,
    clip_y1: i32,
) -> i32 {
    if btns.is_empty() {
        return 0;
    }
    let btn_h = px_i(30, scale);
    let gap8 = px_i(8, scale);
    let mut bx = x;
    let mut by = y;
    for b in btns {
        let bold = matches!(b.kind, BtnKind::Primary | BtnKind::Danger);
        let bw = measure_btn_w(text, b.label, scale, bold);
        if bx > x && bx + bw > x + inner_w {
            bx = x;
            by += btn_h + gap8;
        }
        draw_pill_button(
            surf,
            text,
            pal,
            scale,
            hits,
            hover,
            b.id,
            b.label,
            bx,
            by,
            bw,
            btn_h,
            b.kind,
            b.enabled,
            clip_y0,
            clip_y1,
        );
        bx += bw + gap8;
    }
    (by + btn_h) - y
}

struct TableLayout<const N: usize> {
    col_w: [i32; N],
    hdr_h: i32,
    lh: i32,
    ascent: i32,
    descent: i32,
    wrapped_rows: Vec<(i32, Vec<Vec<String>>)>,
    total_h: i32,
}

fn layout_table<const N: usize>(
    text: &mut TextEngine,
    scale: f32,
    w: i32,
    min_h: i32,
    weights: [i32; N],
    headers: [&str; N],
    rows: &[[String; N]],
) -> TableLayout<N> {
    let cell_px = px_i(8, scale);
    let cell_py = px_i(6, scale);
    let hdr_h = px_i(32, scale);

    let total_w: i32 = weights.iter().sum();
    let mut col_w = [0i32; N];
    let mut used = 0i32;
    for i in 0..N - 1 {
        let cw = ((w as i64 * weights[i] as i64) / total_w.max(1) as i64) as i32;
        col_w[i] = cw.max(px_i(44, scale));
        used += col_w[i];
    }
    col_w[N - 1] = (w - used).max(px_i(44, scale));

    // Grow any column whose translated header needs more room by trimming widest columns.
    let min_col = px_i(44, scale);
    let hdr_min: [i32; N] = std::array::from_fn(|i| {
        let hw = text.layout_line(headers[i], 11.5, scale, FontRole::UiBold).width_phys;
        (hw + cell_px * 2 + px_i(4, scale)).max(min_col)
    });
    for i in 0..N {
        if col_w[i] < hdr_min[i] {
            let mut need = hdr_min[i] - col_w[i];
            for j in 0..N {
                if j == i || need <= 0 {
                    continue;
                }
                let spare = (col_w[j] - hdr_min[j]).max(0);
                let take = spare.min(need);
                col_w[j] -= take;
                col_w[i] += take;
                need -= take;
            }
        }
    }

    let metrics = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular);
    let lh = (metrics.line_height_phys + px_i(2, scale)).max(px_i(16, scale));
    let mut wrapped_rows: Vec<(i32, Vec<Vec<String>>)> = Vec::with_capacity(rows.len());
    let mut body_h = 0i32;
    for row in rows {
        let mut cells = Vec::with_capacity(N);
        let mut max_lines = 1usize;
        for c in 0..N {
            let cw = (col_w[c] - cell_px * 2).max(20);
            let ls = wrap_text(text, &row[c], cw, 12.0, scale, FontRole::UiRegular);
            max_lines = max_lines.max(ls.len());
            cells.push(ls);
        }
        let rh = (max_lines as i32) * lh + cell_py * 2;
        body_h += rh;
        wrapped_rows.push((rh, cells));
    }

    let total_h = (hdr_h + body_h + px_i(2, scale)).max(min_h);
    TableLayout {
        col_w,
        hdr_h,
        lh,
        ascent: metrics.ascent_phys,
        descent: metrics.descent_phys,
        wrapped_rows,
        total_h,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_table<const N: usize>(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    headers: [&str; N],
    layout: &TableLayout<N>,
    selected_row: Option<usize>,
    hover: Option<HitId>,
    row_hit_fn: Option<&dyn Fn(usize) -> HitId>,
    empty_label: &str,
    hits: &mut Vec<HitZone>,
    clip_y0: i32,
    clip_y1: i32,
) -> i32 {
    let px1 = px_i(1, scale);
    let r10 = ModernTokens::radius_px(pal.tok.r_input, w, layout.total_h, scale);
    let cell_px = px_i(8, scale);
    let cell_py = px_i(6, scale);
    let total_h = layout.total_h;

    if y + total_h >= clip_y0 && y <= clip_y1 {
        fill_rounded_rect(surf, x, y, w, total_h, r10, pal.tok.card2);
        // Header strip
        let hdr_bg = if pal.tok.is_light {
            pal.tok.sidebar
        } else {
            mix_rgb(pal.tok.card2, pal.tok.canvas, 0.35)
        };
        fill_rounded_rect(
            surf,
            x + px1,
            y + px1,
            (w - 2 * px1).max(1),
            layout.hdr_h - px1,
            (r10 - px1).max(0),
            hdr_bg,
        );
        let sq_y = y + (layout.hdr_h / 2).max(r10);
        let sq_h = (y + layout.hdr_h - sq_y).max(0);
        if sq_h > 0 {
            surf.fill_rect(x + px1, sq_y, (w - 2 * px1).max(1), sq_h, hdr_bg);
        }
        surf.fill_rect(x + px1, y + layout.hdr_h, (w - 2 * px1).max(1), px1, pal.tok.border);

        let mut cx = x;
        let hmet = text.layout_line("Ag", 11.5, scale, FontRole::UiBold);
        let hy = y + (layout.hdr_h + hmet.ascent_phys - hmet.descent_phys) / 2;
        for c in 0..N {
            if y + layout.hdr_h >= clip_y0 && y <= clip_y1 {
                surf.draw_text(
                    text,
                    cx + cell_px,
                    hy,
                    cx + layout.col_w[c] - cell_px,
                    headers[c],
                    11.5,
                    scale,
                    FontRole::UiBold,
                    pal.tok.muted,
                );
            }
            cx += layout.col_w[c];
        }

        if layout.wrapped_rows.is_empty() {
            let ey = y + layout.hdr_h + (total_h - layout.hdr_h + layout.ascent - layout.descent) / 2;
            let em = text.layout_line(empty_label, 12.0, scale, FontRole::UiRegular);
            let ex = x + (w - em.width_phys).max(0) / 2;
            if ey >= clip_y0 && ey - layout.ascent <= clip_y1 {
                surf.draw_text(
                    text,
                    ex,
                    ey,
                    x + w - cell_px,
                    empty_label,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.muted,
                );
            }
        } else {
            let mut ry = y + layout.hdr_h + px1;
            let bar_w = px_i(3, scale);
            for (idx, (rh, cells)) in layout.wrapped_rows.iter().enumerate() {
                let is_sel = selected_row == Some(idx);
                let is_hov = row_hit_fn.is_some_and(|hf| hover == Some(hf(idx)));
                if ry + *rh >= clip_y0 && ry <= clip_y1 {
                    if is_sel {
                        surf.fill_rect(x + px1, ry, (w - 2 * px1).max(1), *rh, pal.tok.accent_soft);
                        surf.fill_rect(x + px1, ry, bar_w, *rh, pal.tok.accent);
                    } else if is_hov {
                        surf.fill_rect(x + px1, ry, (w - 2 * px1).max(1), *rh, pal.tok.hover);
                    } else if idx % 2 == 1 {
                        let stripe = mix_rgb(pal.tok.card2, pal.tok.card, 0.35);
                        surf.fill_rect(x + px1, ry, (w - 2 * px1).max(1), *rh, stripe);
                    }
                    let fg = pal.tok.text;
                    let mut cx = x;
                    for c in 0..N {
                        if c > 0 {
                            surf.fill_rect(cx, ry, px1, *rh, pal.tok.border);
                        }
                        let mut ly = ry + cell_py;
                        for ln in &cells[c] {
                            if !ln.is_empty() {
                                surf.draw_text(
                                    text,
                                    cx + cell_px,
                                    ly + layout.ascent,
                                    cx + layout.col_w[c] - cell_px,
                                    ln,
                                    12.0,
                                    scale,
                                    FontRole::UiRegular,
                                    fg,
                                );
                            }
                            ly += layout.lh;
                        }
                        cx += layout.col_w[c];
                    }
                    if idx + 1 < layout.wrapped_rows.len() {
                        surf.fill_rect(
                            x + px1,
                            ry + *rh - px1,
                            (w - 2 * px1).max(1),
                            px1,
                            pal.tok.border,
                        );
                    }
                }
                if let Some(hf) = row_hit_fn {
                    push_clipped_hit(
                        hits,
                        hf(idx),
                        Rect::new(x, ry, w, *rh),
                        true,
                        clip_y0,
                        clip_y1,
                    );
                }
                ry += *rh;
            }
        }
        stroke_rounded_rect(surf, x, y, w, total_h, r10, px1, pal.tok.border);
    }

    total_h
}

/// Measure & draw a clickable summary stat pill inside the Hero Health Score Banner.
fn measure_hero_stat_pill_w(text: &mut TextEngine, label: &str, scale: f32) -> i32 {
    let lw = text
        .layout_line(label, 11.5, scale, FontRole::UiBold)
        .width_phys;
    px_i(10, scale) + px_i(7, scale) + px_i(6, scale) + lw + px_i(12, scale)
}

#[allow(clippy::too_many_arguments)]
fn draw_hero_stat_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    hits: &mut Vec<HitZone>,
    hover: Option<HitId>,
    active_filter: FilterMode,
    target_mode: FilterMode,
    sev: CheckSeverity,
    label: &str,
    x: i32,
    y: i32,
    clip_y0: i32,
    clip_y1: i32,
) -> i32 {
    let id = HitId::HeroPill(target_mode);
    let ph = px_i(26, scale);
    let pw = measure_hero_stat_pill_w(text, label, scale);
    if y + ph >= clip_y0 && y <= clip_y1 {
        let (_, soft_bg, soft_bdr, fg, dot) = pal.badge_colors(sev);
        let is_active = active_filter == target_mode;
        let is_hov = hover == Some(id);
        let r = ModernTokens::radius_px(pal.tok.r_pill, pw, ph, scale);
        let px1 = px_i(1, scale);
        let (bg, bdr, text_fg, dot_col) = if is_active {
            (dot, dot, theme::contrast_ink(dot), theme::contrast_ink(dot))
        } else if is_hov {
            (mix_rgb(soft_bg, dot, 0.16), dot, fg, dot)
        } else {
            (soft_bg, soft_bdr, fg, dot)
        };
        fill_rounded_rect(surf, x, y, pw, ph, r, bg);
        stroke_rounded_rect(surf, x, y, pw, ph, r, px1, bdr);
        let d = px_i(7, scale);
        fill_rounded_rect(surf, x + px_i(10, scale), y + (ph - d) / 2, d, d, d / 2, dot_col);
        let met = text.layout_line(label, 11.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            x + px_i(10, scale) + d + px_i(6, scale),
            y + (ph + met.ascent_phys - met.descent_phys) / 2,
            x + pw - px_i(8, scale),
            label,
            11.5,
            scale,
            FontRole::UiBold,
            text_fg,
        );
    }
    push_clipped_hit(hits, id, Rect::new(x, y, pw, ph), true, clip_y0, clip_y1);
    pw
}

/// Draw the Hero Health Score Banner (`12 lpx` C6 Titanium Neon elevated card).
#[allow(clippy::too_many_arguments)]
fn draw_hero_banner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    hits: &mut Vec<HitZone>,
    hover: Option<HitId>,
    summary: &HealthSummary,
    active_filter: FilterMode,
    esports_grade: Option<&EsportsGradeReport>,
    last_scan_time: Option<&str>,
    scans_inflight: usize,
    x: i32,
    y: i32,
    w: i32,
    clip_y0: i32,
    clip_y1: i32,
) -> i32 {
    let pad_x = px_i(18, scale);
    let pad_y = px_i(16, scale);
    let inner_w = (w - pad_x * 2).max(160);
    let ring_d = px_i(68, scale);
    let ring_r = ring_d / 2;
    let ring_thick = px_i(6, scale);
    let btn_h = px_i(30, scale);
    let gap8 = px_i(8, scale);
    let gap14 = px_i(14, scale);

    let rerun_label = if scans_inflight > 0 {
        crate::i18n::tr("Scanning…")
    } else {
        crate::i18n::tr("Re-run Check")
    };
    let export_label = crate::i18n::tr("Export Report");
    let bw_rerun = measure_btn_w(text, rerun_label, scale, true).max(px_i(132, scale));
    let bw_export = measure_btn_w(text, export_label, scale, false).max(px_i(132, scale));
    let right_col_w = bw_rerun.max(bw_export);

    let wide = inner_w >= px_i(570, scale);
    let passed_lbl = crate::i18n::hero_passed_pill(summary.passed);
    let warn_lbl = crate::i18n::hero_warnings_pill(summary.warnings);
    let err_lbl = crate::i18n::hero_errors_pill(summary.errors);
    let p1_w = measure_hero_stat_pill_w(text, &passed_lbl, scale);
    let p2_w = measure_hero_stat_pill_w(text, &warn_lbl, scale);
    let p3_w = measure_hero_stat_pill_w(text, &err_lbl, scale);
    let pills_row_w = p1_w + p2_w + p3_w + gap8 * 2;
    let center_avail_w = if wide {
        (inner_w - ring_d - gap14 - right_col_w - gap14).max(120)
    } else {
        (inner_w - ring_d - gap14).max(120)
    };
    let pills_wrap = pills_row_w > center_avail_w;
    let pill_h = px_i(26, scale);
    let pills_h = if pills_wrap {
        pill_h * 2 + px_i(6, scale)
    } else {
        pill_h
    };

    let (status_title, ring_col, score_str, sub_str, frac) = if summary.scanning {
        (
            crate::i18n::tr("Scanning System Health…"),
            pal.info_vivid,
            "…".to_string(),
            crate::i18n::tr("SCAN").to_string(),
            0.35f32,
        )
    } else {
        let score_lbl = crate::i18n::tr("SCORE").to_string();
        match summary.overall {
            CheckSeverity::Fail => (
                crate::i18n::tr("Issues Found"),
                pal.tok.danger,
                summary.score.to_string(),
                score_lbl,
                summary.score as f32 / 100.0,
            ),
            CheckSeverity::Warn => (
                crate::i18n::tr("Attention Needed"),
                pal.tok.warning,
                summary.score.to_string(),
                score_lbl,
                summary.score as f32 / 100.0,
            ),
            _ => (
                crate::i18n::tr("System Healthy"),
                pal.tok.success,
                summary.score.to_string(),
                score_lbl,
                summary.score as f32 / 100.0,
            ),
        }
    };

    let scan_meta = crate::i18n::hero_scan_meta(
        scans_inflight,
        last_scan_time,
        summary.total,
        esports_grade,
    );
    let title_h = measure_wrapped_height(text, status_title, center_avail_w, 18.0, scale, FontRole::UiBold);
    let sub_h = measure_wrapped_height(text, &scan_meta, center_avail_w, 11.5, scale, FontRole::UiRegular);
    let center_h = title_h + px_i(4, scale) + sub_h + px_i(10, scale) + pills_h;
    let right_stack_h = btn_h * 2 + gap8;

    let body_h = if wide {
        ring_d.max(center_h).max(right_stack_h)
    } else {
        ring_d.max(center_h) + px_i(12, scale) + btn_h
    };
    let card_h = pad_y * 2 + body_h;

    if y + card_h >= clip_y0 && y <= clip_y1 {
        draw_card(surf, x, y, w, card_h, scale, &pal.tok);
    }

    let top_row_h = if wide { body_h } else { ring_d.max(center_h) };
    let ring_cx = x + pad_x + ring_r;
    let ring_cy = y + pad_y + top_row_h / 2;
    if y + card_h >= clip_y0 && y <= clip_y1 {
        let track_col = if pal.tok.is_light {
            pal.tok.border
        } else {
            pal.tok.card2
        };
        let inner_col = mix_rgb(pal.tok.card, ring_col, if pal.tok.is_light { 0.07 } else { 0.11 });
        draw_score_ring(
            surf,
            text,
            ring_cx,
            ring_cy,
            ring_r,
            ring_thick,
            frac,
            track_col,
            ring_col,
            inner_col,
            &score_str,
            &sub_str,
            pal.tok.text,
            pal.tok.muted,
            scale,
        );
    }

    let cx0 = x + pad_x + ring_d + gap14;
    let mut cy = y + pad_y + ((top_row_h - center_h).max(0) / 2);
    if y + card_h >= clip_y0 && y <= clip_y1 {
        draw_wrapped_block(
            surf,
            text,
            status_title,
            cx0,
            cy,
            center_avail_w,
            18.0,
            scale,
            FontRole::UiBold,
            pal.tok.text,
            clip_y0,
            clip_y1,
        );
    }
    cy += title_h + px_i(4, scale);

    if y + card_h >= clip_y0 && y <= clip_y1 {
        draw_wrapped_block(
            surf,
            text,
            &scan_meta,
            cx0,
            cy,
            center_avail_w,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.tok.muted,
            clip_y0,
            clip_y1,
        );
    }
    cy += sub_h + px_i(10, scale);

    // Clickable summary pills: N Passed | N Warnings | N Errors
    let mut px = cx0;
    let mut py = cy;
    let pill_specs = [
        (FilterMode::Passed, CheckSeverity::Pass, passed_lbl.as_str(), p1_w),
        (FilterMode::Warnings, CheckSeverity::Warn, warn_lbl.as_str(), p2_w),
        (FilterMode::Issues, CheckSeverity::Fail, err_lbl.as_str(), p3_w),
    ];
    for (mode, sev, lbl, pw) in pill_specs {
        if px > cx0 && px + pw > cx0 + center_avail_w {
            px = cx0;
            py += pill_h + px_i(6, scale);
        }
        let drawn_w = draw_hero_stat_pill(
            surf,
            text,
            pal,
            scale,
            hits,
            hover,
            active_filter,
            mode,
            sev,
            lbl,
            px,
            py,
            clip_y0,
            clip_y1,
        );
        px += drawn_w + gap8;
    }

    // Prominent accent Re-run Check + Export Report full-pill buttons
    if wide {
        let bx = x + w - pad_x - right_col_w;
        let by = y + pad_y + (body_h - right_stack_h) / 2;
        draw_pill_button(
            surf,
            text,
            pal,
            scale,
            hits,
            hover,
            HitId::RunAllChecks,
            rerun_label,
            bx,
            by,
            right_col_w,
            btn_h,
            BtnKind::Primary,
            scans_inflight == 0,
            clip_y0,
            clip_y1,
        );
        draw_pill_button(
            surf,
            text,
            pal,
            scale,
            hits,
            hover,
            HitId::SaveReport,
            export_label,
            bx,
            by + btn_h + gap8,
            right_col_w,
            btn_h,
            BtnKind::Secondary,
            true,
            clip_y0,
            clip_y1,
        );
    } else {
        let by = y + pad_y + top_row_h + px_i(12, scale);
        let bx = x + pad_x;
        draw_pill_button(
            surf,
            text,
            pal,
            scale,
            hits,
            hover,
            HitId::RunAllChecks,
            rerun_label,
            bx,
            by,
            bw_rerun,
            btn_h,
            BtnKind::Primary,
            scans_inflight == 0,
            clip_y0,
            clip_y1,
        );
        draw_pill_button(
            surf,
            text,
            pal,
            scale,
            hits,
            hover,
            HitId::SaveReport,
            export_label,
            bx + bw_rerun + gap8,
            by,
            bw_export,
            btn_h,
            BtnKind::Secondary,
            true,
            clip_y0,
            clip_y1,
        );
    }

    card_h
}

/// Draw the full-pill Filter Chips bar (`All | Issues | Warnings | Passed`).
#[allow(clippy::too_many_arguments)]
fn draw_filter_bar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    hits: &mut Vec<HitZone>,
    hover: Option<HitId>,
    summary: &HealthSummary,
    active_filter: FilterMode,
    active_tab: usize,
    x: i32,
    y: i32,
    w: i32,
    clip_y0: i32,
    clip_y1: i32,
) -> i32 {
    let chip_h = px_i(28, scale);
    let gap = px_i(8, scale);
    let px1 = px_i(1, scale);
    let dot_d = px_i(6, scale);

    let chips: [(FilterMode, String, Option<Rgb>); 4] = [
        (FilterMode::All, crate::i18n::filter_chip_label("All", summary.total), None),
        (
            FilterMode::Issues,
            crate::i18n::filter_chip_label("Issues", summary.errors),
            Some(pal.tok.danger),
        ),
        (
            FilterMode::Warnings,
            crate::i18n::filter_chip_label("Warnings", summary.warnings),
            Some(pal.tok.warning),
        ),
        (
            FilterMode::Passed,
            crate::i18n::filter_chip_label("Passed", summary.passed),
            Some(pal.tok.success),
        ),
    ];

    let mut cx = x;
    let mut cy = y;
    for (mode, label, dot_opt) in &chips {
        let id = HitId::Filter(*mode);
        let is_active = active_filter == *mode;
        let is_hov = hover == Some(id);
        let role = if is_active {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let met = text.layout_line(label, 11.5, scale, role);
        let dot_extra = if dot_opt.is_some() {
            dot_d + px_i(6, scale)
        } else {
            0
        };
        let cw = px_i(14, scale) + dot_extra + met.width_phys + px_i(14, scale);
        if cx > x && cx + cw > x + w {
            cx = x;
            cy += chip_h + px_i(6, scale);
        }
        if cy + chip_h >= clip_y0 && cy <= clip_y1 {
            let r = ModernTokens::radius_px(pal.tok.r_pill, cw, chip_h, scale);
            let active_bg = match mode {
                FilterMode::All => pal.tok.accent,
                FilterMode::Issues => pal.tok.danger,
                FilterMode::Warnings => pal.tok.warning,
                FilterMode::Passed => pal.tok.success,
            };
            let (bg, bdr, fg, dot_col) = if is_active {
                let ink = theme::contrast_ink(active_bg);
                (active_bg, active_bg, ink, ink)
            } else if is_hov {
                (
                    pal.tok.hover,
                    pal.tok.border_strong,
                    pal.tok.text,
                    dot_opt.unwrap_or(pal.tok.accent),
                )
            } else {
                (
                    pal.tok.card,
                    pal.tok.border,
                    pal.tok.text,
                    dot_opt.unwrap_or(pal.tok.accent),
                )
            };
            fill_rounded_rect(surf, cx, cy, cw, chip_h, r, bg);
            stroke_rounded_rect(surf, cx, cy, cw, chip_h, r, px1, bdr);
            let mut tx = cx + px_i(13, scale);
            if dot_opt.is_some() {
                fill_rounded_rect(
                    surf,
                    tx,
                    cy + (chip_h - dot_d) / 2,
                    dot_d,
                    dot_d,
                    dot_d / 2,
                    dot_col,
                );
                tx += dot_d + px_i(6, scale);
            }
            surf.draw_text(
                text,
                tx,
                cy + (chip_h + met.ascent_phys - met.descent_phys) / 2,
                cx + cw - px_i(8, scale),
                label,
                11.5,
                scale,
                role,
                fg,
            );
        }
        push_clipped_hit(hits, id, Rect::new(cx, cy, cw, chip_h), true, clip_y0, clip_y1);
        cx += cw + gap;
    }

    // Right-aligned subtle context hint if it fits on the same line
    let hint = if active_filter == FilterMode::All {
        crate::i18n::filter_tab_hint(TABS[active_tab])
    } else {
        crate::i18n::tr("Across all 5 diagnostic areas").to_string()
    };
    let hmet = text.layout_line(&hint, 11.0, scale, FontRole::UiRegular);
    if cy == y && cx + px_i(12, scale) + hmet.width_phys <= x + w && y + chip_h >= clip_y0 && y <= clip_y1 {
        surf.draw_text(
            text,
            x + w - hmet.width_phys,
            y + (chip_h + hmet.ascent_phys - hmet.descent_phys) / 2,
            x + w,
            &hint,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.tok.muted,
        );
    }

    (cy + chip_h) - y
}

/// Severity of one EAC gate as a status badge.
fn eac_severity(gate: &EacGate) -> CheckSeverity {
    match gate.severity {
        "ok" => CheckSeverity::Pass,
        "warn" => CheckSeverity::Warn,
        _ => CheckSeverity::Fail,
    }
}

/// Draw the dedicated "Esports Latency Grade" hero card at the top of Tab 0.
#[allow(clippy::too_many_arguments)]
fn draw_esports_hero_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    hits: &mut Vec<HitZone>,
    hover: Option<HitId>,
    report: Option<&EsportsGradeReport>,
    x: i32,
    y: i32,
    w: i32,
    clip_y0: i32,
    clip_y1: i32,
) -> i32 {
    let pad_x = px_i(18, scale);
    let pad_y = px_i(14, scale);
    let gap = px_i(10, scale);
    let inner_x = x + pad_x;
    let inner_w = (w - pad_x * 2).max(160);
    let px1 = px_i(1, scale);
    let r10 = ModernTokens::radius_px(pal.tok.r_input, inner_w, px_i(60, scale), scale);
    let r_card = ModernTokens::radius_px(pal.tok.r_card, w, px_i(200, scale), scale);

    let grade_col = match report.map(|r| r.grade) {
        Some(Grade::SPlus) => (0x38, 0xbd, 0xf8),
        Some(Grade::S) => pal.tok.success,
        Some(Grade::A) => pal.info_vivid,
        Some(Grade::B) => pal.tok.warning,
        Some(Grade::C) => pal.tok.danger,
        None => pal.info_vivid,
    };

    let btn_label = crate::i18n::tr("Re-audit");
    let bw = measure_btn_w(text, btn_label, scale, false);
    let btn_h = px_i(30, scale);
    let badge_sz = px_i(42, scale);
    let hdr_gap = px_i(12, scale);

    let title_str = crate::i18n::tr("Esports Latency Grade");
    let sub_str = match report {
        Some(r) => crate::i18n::esports_sub_tr(r),
        None => crate::i18n::tr("Auditing direct scanout, display sync, idle RAM, timers, CPU governor & input…").into(),
    };
    let title_avail = (inner_w - badge_sz - hdr_gap - bw - hdr_gap).max(100);
    let title_h = measure_wrapped_height(text, title_str, title_avail, 15.0, scale, FontRole::UiBold);
    let sub_h = measure_wrapped_height(text, &sub_str, title_avail, 11.5, scale, FontRole::UiRegular);
    let hdr_h = badge_sz.max(title_h + px_i(2, scale) + sub_h).max(btn_h);

    let tile_pad_x = px_i(11, scale);
    let tile_pad_y = px_i(9, scale);
    let tile_gap = px_i(8, scale);
    let two_cols = inner_w >= px_i(560, scale);
    let col_w = if two_cols {
        (inner_w - tile_gap) / 2
    } else {
        inner_w
    };
    let tile_inner_w = (col_w - tile_pad_x * 2 - px_i(8, scale)).max(80);

    let mut tile_heights: Vec<i32> = Vec::new();
    if let Some(r) = report {
        for chk in &r.checks {
            let pts_txt = format!("{}/{}", chk.points, chk.max_points);
            let pts_w = text.layout_line(&pts_txt, 11.0, scale, FontRole::UiBold).width_phys
                + px_i(8, scale);
            let t_w = (tile_inner_w - pts_w).max(60);
            let chk_title = crate::i18n::tr(chk.title);
            let chk_metric = crate::i18n::esports_check_metric_tr(chk);
            let chk_advice = crate::i18n::esports_check_advice_tr(chk);
            let th = measure_wrapped_height(text, chk_title, t_w, 12.0, scale, FontRole::UiBold);
            let mh = measure_wrapped_height(text, &chk_metric, tile_inner_w, 11.5, scale, FontRole::UiRegular);
            let ah = if chk_advice.is_empty() {
                0
            } else {
                px_i(3, scale)
                    + measure_wrapped_height(text, &chk_advice, tile_inner_w, 10.5, scale, FontRole::UiRegular)
                    + px_i(6, scale)
            };
            tile_heights.push(tile_pad_y * 2 + th + px_i(3, scale) + mh + ah);
        }
    }

    let mut body_h = 0i32;
    if !tile_heights.is_empty() {
        if two_cols {
            for chunk in tile_heights.chunks(2) {
                let rh = chunk.iter().copied().max().unwrap_or(0);
                if body_h > 0 {
                    body_h += tile_gap;
                }
                body_h += rh;
            }
        } else {
            for h in &tile_heights {
                if body_h > 0 {
                    body_h += tile_gap;
                }
                body_h += *h;
            }
        }
    }

    let card_h = pad_y * 2 + hdr_h + if body_h > 0 { gap + body_h } else { 0 };
    if y + card_h >= clip_y0 && y <= clip_y1 {
        draw_card(surf, x, y, w, card_h, scale, &pal.tok);
        let rim = mix_rgb(pal.tok.border, grade_col, if pal.tok.is_light { 0.40 } else { 0.52 });
        stroke_rounded_rect(surf, x, y, w, card_h, r_card, px1, rim);
    }

    let mut cy = y + pad_y;
    if cy + hdr_h >= clip_y0 && cy <= clip_y1 {
        // Vivid grade emblem tile
        let r_badge = ModernTokens::radius_px(pal.tok.r_tile, badge_sz, badge_sz, scale);
        let badge_bg = mix_rgb(pal.tok.card, grade_col, if pal.tok.is_light { 0.16 } else { 0.24 });
        let badge_fg = if pal.tok.is_light {
            mix_rgb(grade_col, (0, 0, 0), 0.28)
        } else {
            grade_col
        };
        let badge_y = cy + (hdr_h - badge_sz) / 2;
        fill_rounded_rect(surf, inner_x, badge_y, badge_sz, badge_sz, r_badge, badge_bg);
        stroke_rounded_rect(surf, inner_x, badge_y, badge_sz, badge_sz, r_badge, px1, grade_col);
        let g_txt = report.map_or("…", |r| r.grade.as_str());
        let gmet = text.layout_line(g_txt, 17.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            inner_x + (badge_sz - gmet.width_phys) / 2,
            badge_y + (badge_sz + gmet.ascent_phys - gmet.descent_phys) / 2,
            inner_x + badge_sz,
            g_txt,
            17.5,
            scale,
            FontRole::UiBold,
            badge_fg,
        );

        let tx = inner_x + badge_sz + hdr_gap;
        let ty = cy + (hdr_h - (title_h + px_i(2, scale) + sub_h)).max(0) / 2;
        draw_wrapped_block(
            surf,
            text,
            title_str,
            tx,
            ty,
            title_avail,
            15.0,
            scale,
            FontRole::UiBold,
            pal.tok.text,
            clip_y0,
            clip_y1,
        );
        draw_wrapped_block(
            surf,
            text,
            &sub_str,
            tx,
            ty + title_h + px_i(2, scale),
            title_avail,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.tok.muted,
            clip_y0,
            clip_y1,
        );
    }

    let bx = inner_x + inner_w - bw;
    let by = cy + (hdr_h - btn_h) / 2;
    draw_pill_button(
        surf,
        text,
        pal,
        scale,
        hits,
        hover,
        HitId::ScanEsports,
        btn_label,
        bx,
        by,
        bw,
        btn_h,
        BtnKind::Secondary,
        true,
        clip_y0,
        clip_y1,
    );

    if let Some(r) = report {
        cy += hdr_h + gap;
        let step = if two_cols { 2 } else { 1 };
        let mut idx = 0usize;
        while idx < r.checks.len() {
            let row_h = if two_cols {
                let h0 = tile_heights[idx];
                let h1 = tile_heights.get(idx + 1).copied().unwrap_or(0);
                h0.max(h1)
            } else {
                tile_heights[idx]
            };
            for c_off in 0..step {
                let ci = idx + c_off;
                if ci >= r.checks.len() {
                    break;
                }
                let chk = &r.checks[ci];
                let tx = inner_x + (c_off as i32) * (col_w + tile_gap);
                let tw = if two_cols && c_off == 1 {
                    inner_x + inner_w - tx
                } else {
                    col_w
                };
                if cy + row_h >= clip_y0 && cy <= clip_y1 {
                    let st_col = match chk.state {
                        CheckState::Pass => pal.tok.success,
                        CheckState::Warn => pal.tok.warning,
                        CheckState::Fail => pal.tok.danger,
                    };
                    fill_rounded_rect(surf, tx, cy, tw, row_h, r10, pal.tok.card2);
                    stroke_rounded_rect(
                        surf,
                        tx,
                        cy,
                        tw,
                        row_h,
                        r10,
                        px1,
                        mix_rgb(pal.tok.border, st_col, 0.30),
                    );
                    let bar_w = px_i(3, scale);
                    fill_rounded_rect(
                        surf,
                        tx + px_i(4, scale),
                        cy + tile_pad_y,
                        bar_w,
                        (row_h - tile_pad_y * 2).max(4),
                        (bar_w / 2).max(1),
                        st_col,
                    );

                    let in_x = tx + tile_pad_x + px_i(4, scale);
                    let in_w = (tw - tile_pad_x * 2 - px_i(4, scale)).max(60);
                    let pts_txt = format!("{}/{}", chk.points, chk.max_points);
                    let pmet = text.layout_line(&pts_txt, 11.0, scale, FontRole::UiBold);
                    let t_w = (in_w - pmet.width_phys - px_i(8, scale)).max(50);
                    let chk_title = crate::i18n::tr(chk.title);
                    let chk_metric = crate::i18n::esports_check_metric_tr(chk);
                    let chk_advice = crate::i18n::esports_check_advice_tr(chk);
                    let th = measure_wrapped_height(text, chk_title, t_w, 12.0, scale, FontRole::UiBold);
                    let pcol = match chk.state {
                        CheckState::Pass => pal.good_fg,
                        CheckState::Warn => pal.warn_fg,
                        CheckState::Fail => pal.bad_fg,
                    };
                    let tmet = text.layout_line("Ag", 12.0, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        in_x + in_w - pmet.width_phys,
                        cy + tile_pad_y + tmet.ascent_phys,
                        in_x + in_w,
                        &pts_txt,
                        11.0,
                        scale,
                        FontRole::UiBold,
                        pcol,
                    );
                    draw_wrapped_block(
                        surf,
                        text,
                        chk_title,
                        in_x,
                        cy + tile_pad_y,
                        t_w,
                        12.0,
                        scale,
                        FontRole::UiBold,
                        pal.tok.text,
                        clip_y0,
                        clip_y1,
                    );
                    let my = cy + tile_pad_y + th + px_i(3, scale);
                    let mh = draw_wrapped_block(
                        surf,
                        text,
                        &chk_metric,
                        in_x,
                        my,
                        in_w,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        pcol,
                        clip_y0,
                        clip_y1,
                    );
                    if !chk_advice.is_empty() {
                        draw_wrapped_block(
                            surf,
                            text,
                            &chk_advice,
                            in_x,
                            my + mh + px_i(3, scale),
                            in_w,
                            10.5,
                            scale,
                            FontRole::UiRegular,
                            pal.tok.muted,
                            clip_y0,
                            clip_y1,
                        );
                    }
                }
            }
            cy += row_h + tile_gap;
            idx += step;
        }
    }

    card_h
}

/// Draw the EAC v2 readiness card: summary pill plus one expandable row per gate. Returns its height.
#[allow(clippy::too_many_arguments)]
fn draw_eac_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    hits: &mut Vec<HitZone>,
    hover: Option<HitId>,
    scan: Option<&EacScan>,
    open: &[bool; eac::GATE_COUNT],
    sev: CheckSeverity,
    x: i32,
    y: i32,
    w: i32,
    clip_y0: i32,
    clip_y1: i32,
) -> i32 {
    let pad_x = px_i(18, scale);
    let pad_y = px_i(14, scale);
    let gap = px_i(9, scale);
    let px1 = px_i(1, scale);
    let inner_x = x + pad_x;
    let inner_w = (w - pad_x * 2).max(120);
    let eac_title = crate::i18n::tr(eac::TITLE);
    let btns = [
        CardBtn {
            id: HitId::CopyEacFix,
            label: crate::i18n::tr("Copy Fix Command"),
            kind: BtnKind::Primary,
            enabled: scan.is_some_and(|s| s.fix_command().is_some()),
        },
        CardBtn {
            id: HitId::ScanProcs,
            label: crate::i18n::tr("Re-check"),
            kind: BtnKind::Secondary,
            enabled: true,
        },
    ];
    let note = if scan.is_some_and(|s| !s.ready) {
        crate::i18n::tr(
            "Read-only check of this PC's boot security. Click a row to show or hide its fix.",
        )
    } else {
        crate::i18n::tr("Read-only check of this PC's boot security.")
    };

    // Measure
    let hdr_h = measure_card_header_h(text, eac_title, sev, &btns, inner_w, scale);
    let pill_h = px_i(26, scale);
    let note_h = measure_wrapped_height(text, note, inner_w, 11.5, scale, FontRole::UiRegular);
    let row_pad = px_i(6, scale);
    let badge_h = px_i(22, scale);
    let badge_col = [CheckSeverity::Pass, CheckSeverity::Warn, CheckSeverity::Fail]
        .into_iter()
        .map(|s| measure_status_badge_w(text, s, scale))
        .max()
        .unwrap_or(0)
        + px_i(10, scale);
    let chev_w = px_i(20, scale);
    let body_w = (inner_w - row_pad - badge_col - chev_w).max(80);
    let mut rows = Vec::new();
    for (idx, g) in scan.iter().flat_map(|s| s.gates.iter()).enumerate() {
        let gtitle = crate::i18n::tr(g.title);
        let title_h = measure_wrapped_height(text, gtitle, body_w, 12.0, scale, FontRole::UiBold);
        let mut body = crate::i18n::eac_gate_detail_tr(g).into_owned();
        if open.get(idx) == Some(&true) && !g.fix.is_empty() {
            body.push_str(&crate::i18n::eac_fix_prefix());
            body.push_str(crate::i18n::tr(g.fix));
        }
        let body_h = measure_wrapped_height(text, &body, body_w, 11.5, scale, FontRole::UiRegular);
        rows.push((g, gtitle, title_h, body, (title_h + body_h).max(badge_h) + row_pad * 2));
    }
    let rows_h: i32 = rows.iter().map(|r| r.4).sum();
    // Red warning under the fix (e.g. lockdown with an out-of-tree GPU driver loaded).
    let warn_text = scan
        .and_then(eac_warning_text)
        .map(|w| crate::i18n::eac_warning_tr(&w).into_owned());
    let warn_h = warn_text.as_deref().map_or(0, |w| {
        gap + measure_wrapped_height(text, w, inner_w, 11.5, scale, FontRole::UiBold)
    });
    let card_h = pad_y * 2 + hdr_h + gap + pill_h + gap + note_h + gap + rows_h + warn_h;

    // Draw
    if y + card_h >= clip_y0 && y <= clip_y1 {
        draw_card(surf, x, y, w, card_h, scale, &pal.tok);
    }
    let mut cy = y + pad_y;
    cy += draw_card_header(
        surf, text, pal, scale, hits, hover, inner_x, cy, inner_w, eac_title, sev, &btns, clip_y0,
        clip_y1,
    ) + gap;

    if cy + pill_h >= clip_y0 && cy <= clip_y1 {
        let label = scan.map_or_else(
            || crate::i18n::tr("Checking…").to_string(),
            crate::i18n::eac_summary_tr,
        );
        let (_, bg, bdr, fg, dot) = pal.badge_colors(sev);
        let pw = measure_hero_stat_pill_w(text, &label, scale).min(inner_w);
        let r = ModernTokens::radius_px(pal.tok.r_pill, pw, pill_h, scale);
        fill_rounded_rect(surf, inner_x, cy, pw, pill_h, r, bg);
        stroke_rounded_rect(surf, inner_x, cy, pw, pill_h, r, px1, bdr);
        let d = px_i(7, scale);
        let dx = inner_x + px_i(10, scale);
        fill_rounded_rect(surf, dx, cy + (pill_h - d) / 2, d, d, d / 2, dot);
        let met = text.layout_line(&label, 11.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            dx + d + px_i(6, scale),
            cy + (pill_h + met.ascent_phys - met.descent_phys) / 2,
            inner_x + pw - px_i(6, scale),
            &label,
            11.5,
            scale,
            FontRole::UiBold,
            fg,
        );
    }
    cy += pill_h + gap;
    cy += draw_wrapped_block(
        surf,
        text,
        note,
        inner_x,
        cy,
        inner_w,
        11.5,
        scale,
        FontRole::UiRegular,
        pal.tok.muted,
        clip_y0,
        clip_y1,
    ) + gap;

    for (idx, (g, gtitle, title_h, body, row_h)) in rows.iter().enumerate() {
        let id = HitId::EacGate(idx);
        let expandable = !g.fix.is_empty();
        if cy + row_h >= clip_y0 && cy <= clip_y1 {
            if expandable && hover == Some(id) {
                surf.fill_rect(inner_x, cy, inner_w, *row_h, pal.tok.hover);
            }
            surf.fill_rect(inner_x, cy, inner_w, px1, pal.tok.border);
            draw_status_badge(
                surf,
                text,
                pal,
                scale,
                inner_x + row_pad,
                cy + row_pad,
                eac_severity(g),
            );
            if expandable {
                let (u, v) = (px_i(4, scale) as f32, px_i(4, scale) as f32);
                let ax = (inner_x + inner_w - px_i(14, scale)) as f32;
                let ay = (cy + row_pad + badge_h / 2) as f32;
                let dir = if open[idx] { -0.5 } else { 0.5 };
                let st = (scale * 1.2).max(1.0);
                for side in [-1.0f32, 1.0] {
                    draw_line_aa(
                        surf,
                        ax + side * u,
                        ay - v * dir,
                        ax,
                        ay + v * dir,
                        st,
                        pal.tok.muted,
                    );
                }
            }
        }
        let tx = inner_x + row_pad + badge_col;
        draw_wrapped_block(
            surf,
            text,
            gtitle,
            tx,
            cy + row_pad,
            body_w,
            12.0,
            scale,
            FontRole::UiBold,
            pal.tok.text,
            clip_y0,
            clip_y1,
        );
        draw_wrapped_block(
            surf,
            text,
            body,
            tx,
            cy + row_pad + title_h,
            body_w,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.tok.muted,
            clip_y0,
            clip_y1,
        );
        if expandable {
            push_clipped_hit(
                hits,
                id,
                Rect::new(inner_x, cy, inner_w, *row_h),
                true,
                clip_y0,
                clip_y1,
            );
        }
        cy += row_h;
    }
    if let Some(w) = warn_text.as_deref() {
        cy += gap;
        draw_wrapped_block(
            surf,
            text,
            w,
            inner_x,
            cy,
            inner_w,
            11.5,
            scale,
            FontRole::UiBold,
            pal.tok.danger,
            clip_y0,
            clip_y1,
        );
    }
    card_h
}

/// Extra modal text after the copied fix: the red warning (if any) and the undo command.
fn eac_copy_footer(scan: &EacScan) -> String {
    let mut out = String::new();
    if let Some(w) = scan.fix_warning() {
        out.push_str("\n\n");
        out.push_str(w);
    } else {
        out.push_str(&format!("\n\nTo undo: {}", eac::BOOT_PARAMS_UNDO_COMMAND));
    }
    out
}

/// Red warning + exact undo command for the EAC fix, when the scan attached one.
fn eac_warning_text(scan: &EacScan) -> Option<String> {
    let w = scan.fix_warning()?;
    Some(w.to_string())
}

// ---------------------------------------------------------------------------
// Main C6 Titanium Neon Frame Renderer
// ---------------------------------------------------------------------------

/// Logical sidebar width floor, and the fixed parts of one nav item around its label:
/// outer pad 12 + icon inset 13 + icon 17 + gap 9, then gap 6 + dot 7 + dot inset 12 + outer pad 12.
const SIDEBAR_MIN_W: i32 = 252;
const NAV_ITEM_CHROME_W: i32 = 12 + 13 + 17 + 9 + 6 + 7 + 12 + 12 + 4; // + 4 rounding slack

/// Sidebar width that fits every nav label in its bold (selected) style, so a selected
/// tab never clips its last letters into the status dot.
fn sidebar_width(text: &mut TextEngine, scale: f32) -> i32 {
    let widest = TABS
        .iter()
        .map(|t| {
            let w_en = text.layout_line(t, 12.0, scale, FontRole::UiBold).width_phys;
            let w_tr = text
                .layout_line(crate::i18n::tr(t), 12.0, scale, FontRole::UiBold)
                .width_phys;
            w_en.max(w_tr)
        })
        .max()
        .unwrap_or(0);
    let brand_w = text
        .layout_line(crate::i18n::tr(DISPLAY_NAME), 14.0, scale, FontRole::UiBold)
        .width_phys
        .max(
            text.layout_line(crate::i18n::tr("Health Diagnostics"), 10.5, scale, FontRole::UiRegular)
                .width_phys,
        );
    let run_btn_w = text
        .layout_line(crate::i18n::tr("Run Check Again"), 12.0, scale, FontRole::UiBold)
        .width_phys
        + px_i(56, scale);
    px_i(SIDEBAR_MIN_W, scale)
        .max(widest + px_i(NAV_ITEM_CHROME_W, scale))
        .max(brand_w + px_i(12 + 30 + 10 + 14, scale))
        .max(run_btn_w)
}

fn render_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    scale: f32,
) {
    let snap = theme::current_theme();
    let pal = Palette::from_mode(state.effective_light(), &snap.accent);
    let win_w = surf.width() as i32;
    let win_h = surf.height() as i32;
    state.hits.clear();
    RENDER_PRESSED_HIT.with(|c| c.set(state.pressed_hit));

    let diag_items = build_diagnostics(&state.data);
    let summary = summarize_health(&diag_items, state.scans_inflight, state.data.has_any());

    let px1 = px_i(1, scale);
    let r10 = px_i(pal.tok.r_input, scale);
    let r12 = px_i(pal.tok.r_card, scale);
    let sb_w = sidebar_width(text, scale);
    let btn_h = px_i(30, scale);

    // 1. Canvas background (#060709 dark / #f5f6f9 light)
    surf.clear(pal.tok.canvas);

    // 2. Main right column
    let main_x = sb_w;
    let main_w = (win_w - sb_w).max(200);
    let mut top_y = 0i32;

    // Reserve height for optional gate banner pinned at top of right column
    if let Some(ref why) = state.gate_reason {
        let why_tr = crate::i18n::safety_tr(why);
        let gpad_x = px_i(14, scale);
        let gpad_y = px_i(8, scale);
        let gmargin = px_i(10, scale);
        let gh_text = measure_wrapped_height(
            text,
            &why_tr,
            (main_w - gmargin * 2 - gpad_x * 2).max(80),
            11.5,
            scale,
            FontRole::UiRegular,
        );
        top_y = gmargin + gh_text + gpad_y * 2 + px_i(4, scale);
    }

    let scroll_bar_w = px_i(12, scale);
    let vp_y0 = top_y;
    let vp_y1 = win_h;
    state.viewport_y0 = vp_y0;
    state.viewport_h = (vp_y1 - vp_y0).max(1);

    let pad_x = px_i(20, scale);
    let pad_y = px_i(16, scale);
    let gap = px_i(12, scale);
    let card_pad_x = px_i(18, scale);
    let card_pad_y = px_i(14, scale);
    let card_gap = px_i(9, scale);
    let content_x = main_x + pad_x;
    let content_w = (main_w - pad_x * 2 - scroll_bar_w).max(240);
    let inner_w = (content_w - card_pad_x * 2).max(120);

    let scroll = state.current_scroll();
    let mut y = vp_y0 + pad_y - scroll;

    // 2a. Hero Health Score Banner (12 lpx elevated C6 card)
    let hero_h = draw_hero_banner(
        surf,
        text,
        &pal,
        scale,
        &mut state.hits,
        state.hover_hit,
        &summary,
        state.filter_mode,
        state.data.esports_grade.as_ref(),
        state.last_scan_time.as_deref(),
        state.scans_inflight,
        content_x,
        y,
        content_w,
        vp_y0,
        vp_y1,
    );
    y += hero_h + gap;

    // 2b. Filterable Diagnostic Chips Bar (All | Issues | Warnings | Passed)
    let filter_h = draw_filter_bar(
        surf,
        text,
        &pal,
        scale,
        &mut state.hits,
        state.hover_hit,
        &summary,
        state.filter_mode,
        state.active_tab,
        content_x,
        y,
        content_w,
        vp_y0,
        vp_y1,
    );
    y += filter_h + gap;

    // 2c. Either Unified Filterable Diagnostic Cards List (when filtered) OR Active Tab Cards (when All)
    if state.filter_mode != FilterMode::All {
        let matched: Vec<&DiagnosticItem> = diag_items
            .iter()
            .filter(|it| filter_matches(it.severity, state.filter_mode))
            .collect();

        if matched.is_empty() {
            let empty_msg = match state.filter_mode {
                FilterMode::Issues => crate::i18n::tr(
                    "No failing checks — all scanned diagnostics are clear of critical errors.",
                ),
                FilterMode::Warnings => crate::i18n::tr(
                    "No warnings detected across processes, hardware, display, audio, storage, or shell.",
                ),
                FilterMode::Passed => {
                    crate::i18n::tr("No checks have passed yet — diagnostics may still be scanning.")
                }
                FilterMode::All => crate::i18n::tr("No diagnostic checks found."),
            };
            let mh = measure_wrapped_height(
                text,
                empty_msg,
                inner_w,
                12.5,
                scale,
                FontRole::UiRegular,
            );
            let card_h = card_pad_y * 2 + px_i(26, scale) + card_gap + mh + card_gap + btn_h;
            if y + card_h >= vp_y0 && y <= vp_y1 {
                draw_card(surf, content_x, y, content_w, card_h, scale, &pal.tok);
            }
            let mut cy = y + card_pad_y;
            if y + card_h >= vp_y0 && y <= vp_y1 {
                draw_status_badge(
                    surf,
                    text,
                    &pal,
                    scale,
                    content_x + card_pad_x,
                    cy,
                    CheckSeverity::Pass,
                );
            }
            cy += px_i(26, scale) + card_gap;
            cy += draw_wrapped_block(
                surf,
                text,
                empty_msg,
                content_x + card_pad_x,
                cy,
                inner_w,
                12.5,
                scale,
                FontRole::UiRegular,
                pal.tok.text,
                vp_y0,
                vp_y1,
            ) + card_gap;
            let show_all_lbl = crate::i18n::tr("Show All Checks");
            let bw_all = measure_btn_w(text, show_all_lbl, scale, true);
            draw_pill_button(
                surf,
                text,
                &pal,
                scale,
                &mut state.hits,
                state.hover_hit,
                HitId::Filter(FilterMode::All),
                show_all_lbl,
                content_x + card_pad_x,
                cy,
                bw_all,
                btn_h,
                BtnKind::Primary,
                true,
                vp_y0,
                vp_y1,
            );
            y += card_h + gap;
        } else {
            for item in matched {
                let mut btns = Vec::new();
                if let Some((aid, albl, akind)) = item.action {
                    let enabled = match aid {
                        HitId::StartRamTest => !state.ram_running,
                        _ => true,
                    };
                    btns.push(CardBtn {
                        id: aid,
                        label: crate::i18n::tr(albl),
                        kind: akind,
                        enabled,
                    });
                }
                btns.push(CardBtn {
                    id: HitId::OpenCheckTab(item.tab_idx),
                    label: crate::i18n::tr("Open…"),
                    kind: BtnKind::Secondary,
                    enabled: true,
                });

                let item_title = crate::i18n::tr(item.title);
                let item_cat = crate::i18n::tr(item.category);
                let item_detail = crate::i18n::diag_detail_tr(
                    item.tab_idx,
                    item.category,
                    &state.data,
                    &item.detail,
                );
                let hdr_h = measure_card_header_h(text, item_title, item.severity, &btns, inner_w, scale);
                let cat_h = px_i(22, scale);
                let det_h = measure_wrapped_height(
                    text,
                    &item_detail,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let card_h = card_pad_y * 2 + hdr_h + px_i(6, scale) + cat_h + px_i(8, scale) + det_h;
                if y + card_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, card_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    content_x + card_pad_x,
                    cy,
                    inner_w,
                    item_title,
                    item.severity,
                    &btns,
                    vp_y0,
                    vp_y1,
                ) + px_i(6, scale);
                if cy + cat_h >= vp_y0 && cy <= vp_y1 {
                    draw_category_pill(
                        surf,
                        text,
                        &pal,
                        scale,
                        content_x + card_pad_x,
                        cy,
                        item_cat,
                    );
                }
                cy += cat_h + px_i(8, scale);
                draw_wrapped_block(
                    surf,
                    text,
                    &item_detail,
                    content_x + card_pad_x,
                    cy,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.muted,
                    vp_y0,
                    vp_y1,
                );
                y += card_h + gap;
            }
        }
    } else {
        // Section H1 Heading for Active Tab
        let h1_metrics = text.layout_line("Ag", 17.5, scale, FontRole::UiBold);
        let h1_h = h1_metrics.line_height_phys + px_i(2, scale);
        if y + h1_h >= vp_y0 && y <= vp_y1 {
            surf.draw_text(
                text,
                content_x,
                y + h1_metrics.ascent_phys,
                content_x + content_w,
                crate::i18n::tr(TAB_HEADINGS[state.active_tab]),
                17.5,
                scale,
                FontRole::UiBold,
                pal.tok.text,
            );
        }
        y += h1_h + px_i(8, scale);

        let bx0 = content_x + card_pad_x;

        match state.active_tab {
            0 => {
                // Hero Card: Esports Latency Grade (S+..C)
                y += draw_esports_hero_card(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    state.data.esports_grade.as_ref(),
                    content_x,
                    y,
                    content_w,
                    vp_y0,
                    vp_y1,
                ) + gap;

                // Card 0: Anti-Cheat Readiness (Kernel & Boot Security)
                y += draw_eac_card(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    state.data.eac.as_ref(),
                    &state.eac_open,
                    diag_items[EAC_ITEM].severity,
                    content_x,
                    y,
                    content_w,
                    vp_y0,
                    vp_y1,
                ) + gap;

                // Card 1: Invisible GPU Processes & Game Leftovers
                let sev0 = diag_items[0].severity;
                let proc_card_title = crate::i18n::tr("Invisible GPU Processes & Game Leftovers");
                let hdr_btns = [CardBtn {
                    id: HitId::ScanProcs,
                    label: crate::i18n::tr("Scan Processes"),
                    kind: BtnKind::Secondary,
                    enabled: true,
                }];
                let hdr_h = measure_card_header_h(
                    text,
                    proc_card_title,
                    sev0,
                    &hdr_btns,
                    inner_w,
                    scale,
                );
                let sum_h = measure_wrapped_height(
                    text,
                    &state.proc_summary,
                    inner_w,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                );
                let proc_rows: Vec<[String; 4]> = state
                    .proc_items
                    .iter()
                    .map(|it| {
                        let reasons: Vec<String> = it
                            .reasons
                            .iter()
                            .map(|r| crate::i18n::translate_proc_reason(r).into_owned())
                            .collect();
                        [
                            it.name.clone(),
                            it.pid.to_string(),
                            crate::i18n::format_idle_cpu(it.idle_min, it.cpu_pct),
                            reasons.join("; "),
                        ]
                    })
                    .collect();
                let proc_headers = [
                    crate::i18n::tr("Process"),
                    crate::i18n::tr("PID"),
                    crate::i18n::tr("Idle / CPU"),
                    crate::i18n::tr("Reason"),
                ];
                let proc_tbl = layout_table(
                    text,
                    scale,
                    inner_w,
                    px_i(124, scale),
                    [24, 11, 16, 49],
                    proc_headers,
                    &proc_rows,
                );
                // Only offer the row actions when a flagged process is actually selected.
                let has_sel = state
                    .selected_proc_row
                    .is_some_and(|i| i < state.proc_items.len());
                let foot_btns = [
                    CardBtn {
                        id: HitId::CloseProc,
                        label: crate::i18n::tr("Close Cleanly (SIGTERM)"),
                        kind: BtnKind::Danger,
                        enabled: has_sel,
                    },
                    CardBtn {
                        id: HitId::IgnoreProc,
                        label: crate::i18n::tr("Ignore App"),
                        kind: BtnKind::Secondary,
                        enabled: has_sel,
                    },
                ];
                let foot_h = measure_btn_row_h(text, &foot_btns, inner_w, scale);
                let c1_h = card_pad_y * 2
                    + hdr_h
                    + card_gap
                    + sum_h
                    + card_gap
                    + proc_tbl.total_h
                    + card_gap
                    + foot_h;
                if y + c1_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c1_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    proc_card_title,
                    sev0,
                    &hdr_btns,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                cy += draw_wrapped_block(
                    surf,
                    text,
                    &state.proc_summary,
                    bx0,
                    cy,
                    inner_w,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.muted,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                cy += draw_table(
                    surf,
                    text,
                    &pal,
                    scale,
                    bx0,
                    cy,
                    inner_w,
                    proc_headers,
                    &proc_tbl,
                    state.selected_proc_row,
                    state.hover_hit,
                    Some(&HitId::ProcRow),
                    crate::i18n::tr("No stuck hidden GPU processes or orphaned helpers detected."),
                    &mut state.hits,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                draw_btn_row(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    &foot_btns,
                    vp_y0,
                    vp_y1,
                );
                y += c1_h + gap;

                // Card 2: Gaming Hardware Path & Latency Audit (Read-Only)
                let sev1 = diag_items[1].severity;
                let hw_card_title =
                    crate::i18n::tr("Gaming Hardware Path & Latency Audit (Read-Only)");
                let hdr2_h = measure_card_header_h(
                    text,
                    hw_card_title,
                    sev1,
                    &[],
                    inner_w,
                    scale,
                );
                let hw_headers = [
                    crate::i18n::tr("Device"),
                    crate::i18n::tr("Bus / Path"),
                    crate::i18n::tr("Status"),
                    crate::i18n::tr("Advice"),
                ];
                let hw_tbl = layout_table(
                    text,
                    scale,
                    inner_w,
                    px_i(150, scale),
                    [20, 22, 29, 29],
                    hw_headers,
                    &state.hw_rows,
                );
                let c2_h = card_pad_y * 2 + hdr2_h + card_gap + hw_tbl.total_h;
                if y + c2_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c2_h, scale, &pal.tok);
                }
                let mut cy2 = y + card_pad_y;
                cy2 += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy2,
                    inner_w,
                    hw_card_title,
                    sev1,
                    &[],
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                draw_table(
                    surf,
                    text,
                    &pal,
                    scale,
                    bx0,
                    cy2,
                    inner_w,
                    hw_headers,
                    &hw_tbl,
                    None,
                    None,
                    None,
                    crate::i18n::tr("No USB gaming peripherals or PCIe GPU/NVMe devices detected."),
                    &mut state.hits,
                    vp_y0,
                    vp_y1,
                );
                y += c2_h + gap;
            }
            1 => {
                // Card 1: GPU Driver, Decode, Vulkan & Environment
                let sev2 = diag_items[2].severity;
                let gpu_card_title =
                    crate::i18n::tr("GPU Driver, Decode, Vulkan & Environment");
                let btns1 = [CardBtn {
                    id: HitId::ScanGpu,
                    label: crate::i18n::tr("Scan Graphics"),
                    kind: BtnKind::Secondary,
                    enabled: true,
                }];
                let hdr1_h = measure_card_header_h(
                    text,
                    gpu_card_title,
                    sev2,
                    &btns1,
                    inner_w,
                    scale,
                );
                let body_h = measure_wrapped_height(
                    text,
                    &state.gpu_info_text,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let c1_h = card_pad_y * 2 + hdr1_h + card_gap + body_h;
                if y + c1_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c1_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    gpu_card_title,
                    sev2,
                    &btns1,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                draw_wrapped_block(
                    surf,
                    text,
                    &state.gpu_info_text,
                    bx0,
                    cy,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.text,
                    vp_y0,
                    vp_y1,
                );
                y += c1_h + gap;

                // Card 2: 2-Tier GPU VRAM Health & Memory Test
                let sev3 = diag_items[3].severity;
                let vram_card_title =
                    crate::i18n::tr("2-Tier GPU VRAM Health & Memory Test");
                let btns2 = [CardBtn {
                    id: HitId::RunVramTest,
                    label: crate::i18n::tr(if state.vram_running {
                        "Running VRAM Test…"
                    } else {
                        "Run Quick VRAM Pattern Test"
                    }),
                    kind: BtnKind::Primary,
                    enabled: !state.vram_running,
                }];
                let hdr2_h = measure_card_header_h(
                    text,
                    vram_card_title,
                    sev3,
                    &btns2,
                    inner_w,
                    scale,
                );
                let vh1 = measure_wrapped_height(
                    text,
                    &state.vram_text,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let vh2 = measure_wrapped_height(
                    text,
                    &state.vram_test_text,
                    inner_w,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                );
                let c2_h = card_pad_y * 2 + hdr2_h + card_gap + vh1 + card_gap + vh2;
                if y + c2_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c2_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    vram_card_title,
                    sev3,
                    &btns2,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                cy += draw_wrapped_block(
                    surf,
                    text,
                    &state.vram_text,
                    bx0,
                    cy,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.text,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                draw_wrapped_block(
                    surf,
                    text,
                    &state.vram_test_text,
                    bx0,
                    cy,
                    inner_w,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.muted,
                    vp_y0,
                    vp_y1,
                );
                y += c2_h + gap;

                // Card 3: Display Link & Cable Health
                let sev4 = diag_items[4].severity;
                let disp_card_title = crate::i18n::tr("Display Link & Cable Health");
                let hdr3_h = measure_card_header_h(
                    text,
                    disp_card_title,
                    sev4,
                    &[],
                    inner_w,
                    scale,
                );
                let disp_headers = [
                    crate::i18n::tr("Output"),
                    crate::i18n::tr("Mode"),
                    crate::i18n::tr("Link Rate"),
                    crate::i18n::tr("Compression"),
                    crate::i18n::tr("Cable Health"),
                ];
                let disp_tbl = layout_table(
                    text,
                    scale,
                    inner_w,
                    px_i(118, scale),
                    [22, 17, 18, 17, 26],
                    disp_headers,
                    &state.disp_rows,
                );
                let c3_h = card_pad_y * 2 + hdr3_h + card_gap + disp_tbl.total_h;
                if y + c3_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c3_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    disp_card_title,
                    sev4,
                    &[],
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                draw_table(
                    surf,
                    text,
                    &pal,
                    scale,
                    bx0,
                    cy,
                    inner_w,
                    disp_headers,
                    &disp_tbl,
                    None,
                    None,
                    None,
                    crate::i18n::tr("No active display connectors reported."),
                    &mut state.hits,
                    vp_y0,
                    vp_y1,
                );
                y += c3_h + gap;
            }
            2 => {
                // Card 1: Audio Stack
                let sev5 = diag_items[5].severity;
                let audio_title =
                    crate::i18n::tr("Audio Stack (PipeWire, WirePlumber, Dummy Output, BT HFP)");
                let btns1 = [CardBtn {
                    id: HitId::RestartAudio,
                    label: crate::i18n::tr("Restart Audio Stack"),
                    kind: BtnKind::Secondary,
                    enabled: state.gate_reason.is_none() && !state.action_inflight,
                }];
                let hdr1_h = measure_card_header_h(
                    text,
                    audio_title,
                    sev5,
                    &btns1,
                    inner_w,
                    scale,
                );
                let ah = measure_wrapped_height(
                    text,
                    &state.audio_text,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let c1_h = card_pad_y * 2 + hdr1_h + card_gap + ah;
                if y + c1_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c1_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    audio_title,
                    sev5,
                    &btns1,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                draw_wrapped_block(
                    surf,
                    text,
                    &state.audio_text,
                    bx0,
                    cy,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.text,
                    vp_y0,
                    vp_y1,
                );
                y += c1_h + gap;

                // Card 2: Bluetooth Controller
                let sev6 = diag_items[6].severity;
                let bt_title = crate::i18n::tr("Bluetooth Controller (Firmware & USB Radio)");
                let hdr2_h = measure_card_header_h(
                    text,
                    bt_title,
                    sev6,
                    &[],
                    inner_w,
                    scale,
                );
                let bth = measure_wrapped_height(
                    text,
                    &state.bt_text,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let c2_h = card_pad_y * 2 + hdr2_h + card_gap + bth;
                if y + c2_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c2_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    bt_title,
                    sev6,
                    &[],
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                draw_wrapped_block(
                    surf,
                    text,
                    &state.bt_text,
                    bx0,
                    cy,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.text,
                    vp_y0,
                    vp_y1,
                );
                y += c2_h + gap;

                // Card 3: Network Troubleshooter
                let sev7 = diag_items[7].severity;
                let net_title =
                    crate::i18n::tr("Network Troubleshooter (Link → Router → DNS → Internet)");
                let btns3 = [
                    CardBtn {
                        id: HitId::ProbeNet,
                        label: crate::i18n::tr("Test Internet Reachability"),
                        kind: BtnKind::Secondary,
                        enabled: true,
                    },
                    CardBtn {
                        id: HitId::FlushDns,
                        label: crate::i18n::tr("Flush DNS Cache"),
                        kind: BtnKind::Secondary,
                        enabled: state.gate_reason.is_none() && !state.action_inflight,
                    },
                ];
                let hdr3_h = measure_card_header_h(
                    text,
                    net_title,
                    sev7,
                    &btns3,
                    inner_w,
                    scale,
                );
                let nh = measure_wrapped_height(
                    text,
                    &state.net_text,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let c3_h = card_pad_y * 2 + hdr3_h + card_gap + nh;
                if y + c3_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c3_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    net_title,
                    sev7,
                    &btns3,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                draw_wrapped_block(
                    surf,
                    text,
                    &state.net_text,
                    bx0,
                    cy,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.text,
                    vp_y0,
                    vp_y1,
                );
                y += c3_h + gap;
            }
            3 => {
                // Card 1: Storage, TRIM, NTFS & Packages
                let sev8 = diag_items[8].severity;
                let st_title = crate::i18n::tr("Storage, TRIM, NTFS & Packages");
                let btns1 = [
                    CardBtn {
                        id: HitId::ScanStorageSmart,
                        label: crate::i18n::tr("Check SMART & Packages"),
                        kind: BtnKind::Secondary,
                        enabled: true,
                    },
                    CardBtn {
                        id: HitId::RepairPackages,
                        label: crate::i18n::tr("Repair Packages"),
                        kind: BtnKind::Secondary,
                        enabled: true,
                    },
                ];
                let hdr1_h = measure_card_header_h(
                    text,
                    st_title,
                    sev8,
                    &btns1,
                    inner_w,
                    scale,
                );
                let sth = measure_wrapped_height(
                    text,
                    &state.storage_text,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let c1_h = card_pad_y * 2 + hdr1_h + card_gap + sth;
                if y + c1_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c1_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    st_title,
                    sev8,
                    &btns1,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                draw_wrapped_block(
                    surf,
                    text,
                    &state.storage_text,
                    bx0,
                    cy,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.text,
                    vp_y0,
                    vp_y1,
                );
                y += c1_h + gap;

                // Card 2: System Memory Health & Live Test
                let sev9 = diag_items[9].severity;
                let ram_title = crate::i18n::tr("System Memory Health & Live Test");
                let hdr2_h = measure_card_header_h(
                    text,
                    ram_title,
                    sev9,
                    &[],
                    inner_w,
                    scale,
                );
                let rh1 = measure_wrapped_height(
                    text,
                    &state.ram_text,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let ram_btns = [
                    CardBtn {
                        id: HitId::StartRamTest,
                        label: crate::i18n::tr("Run Quick Live RAM Test"),
                        kind: BtnKind::Primary,
                        enabled: !state.ram_running,
                    },
                    CardBtn {
                        id: HitId::CancelRamTest,
                        label: crate::i18n::tr("Cancel"),
                        kind: BtnKind::Secondary,
                        enabled: state.ram_running,
                    },
                    CardBtn {
                        id: HitId::BootMemtest,
                        label: crate::i18n::tr("Boot Memory Test & Instructions"),
                        kind: BtnKind::Danger,
                        enabled: true,
                    },
                ];
                let ram_btn_h = measure_btn_row_h(text, &ram_btns, inner_w, scale);
                let prog_h = px_i(12, scale);
                let prog_extra = if state.ram_running {
                    prog_h + card_gap
                } else {
                    0
                };
                let rh2 = measure_wrapped_height(
                    text,
                    &state.ram_test_text,
                    inner_w,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                );
                let c2_h = card_pad_y * 2
                    + hdr2_h
                    + card_gap
                    + rh1
                    + card_gap
                    + ram_btn_h
                    + card_gap
                    + prog_extra
                    + rh2;
                if y + c2_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c2_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    ram_title,
                    sev9,
                    &[],
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                cy += draw_wrapped_block(
                    surf,
                    text,
                    &state.ram_text,
                    bx0,
                    cy,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.text,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                cy += draw_btn_row(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    &ram_btns,
                    vp_y0,
                    vp_y1,
                ) + card_gap;

                if state.ram_running {
                    if cy + prog_h >= vp_y0 && cy <= vp_y1 {
                        let pr = ModernTokens::radius_px(pal.tok.r_pill, inner_w, prog_h, scale);
                        fill_rounded_rect(surf, bx0, cy, inner_w, prog_h, pr, pal.tok.card2);
                        stroke_rounded_rect(surf, bx0, cy, inner_w, prog_h, pr, px1, pal.tok.border);
                        let frac = (state.ram_prog_cur as f32 / state.ram_prog_max.max(1) as f32)
                            .clamp(0.0, 1.0);
                        let fw = ((inner_w - 2 * px1) as f32 * frac).round() as i32;
                        if fw > 0 {
                            let ih = (prog_h - 2 * px1).max(2);
                            let fr = ModernTokens::radius_px(pal.tok.r_pill, fw, ih, scale);
                            fill_rounded_rect(
                                surf,
                                bx0 + px1,
                                cy + px1,
                                fw.max(ih).min(inner_w - 2 * px1),
                                ih,
                                fr,
                                pal.tok.accent,
                            );
                        }
                    }
                    cy += prog_h + card_gap;
                }

                draw_wrapped_block(
                    surf,
                    text,
                    &state.ram_test_text,
                    bx0,
                    cy,
                    inner_w,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.muted,
                    vp_y0,
                    vp_y1,
                );
                y += c2_h + gap;
            }
            CHECKUP_TAB => {
                y += checkup_ui::draw_checkup_tab(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    &state.checkup,
                    content_x,
                    y,
                    content_w,
                    vp_y0,
                    vp_y1,
                ) + gap;
            }
            STRESS_TAB => {
                y += stress_ui::draw_stress_tab(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    &state.stress,
                    content_x,
                    y,
                    content_w,
                    vp_y0,
                    vp_y1,
                ) + gap;
            }
            _ => {
                // Card 1: Shell Health & Background Services
                let sev10 = diag_items[10].severity;
                let shell_card_title =
                    crate::i18n::tr("Shell Health & Background Services");
                let btns1 = [
                    CardBtn {
                        id: HitId::RunDoctor,
                        label: crate::i18n::tr("Run Shell Doctor"),
                        kind: BtnKind::Secondary,
                        enabled: true,
                    },
                    CardBtn {
                        id: HitId::RestartShellSvc,
                        label: crate::i18n::tr("Restart Failed Shell Service"),
                        kind: BtnKind::Secondary,
                        enabled: state.gate_reason.is_none() && !state.action_inflight,
                    },
                ];
                let hdr1_h = measure_card_header_h(
                    text,
                    shell_card_title,
                    sev10,
                    &btns1,
                    inner_w,
                    scale,
                );
                let sh_h = measure_wrapped_height(
                    text,
                    &state.shell_text,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let log_h = px_i(120, scale);
                let c1_h = card_pad_y * 2 + hdr1_h + card_gap + sh_h + card_gap + log_h;
                if y + c1_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c1_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    shell_card_title,
                    sev10,
                    &btns1,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                cy += draw_wrapped_block(
                    surf,
                    text,
                    &state.shell_text,
                    bx0,
                    cy,
                    inner_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.text,
                    vp_y0,
                    vp_y1,
                ) + card_gap;

                // Modern 10 lpx monospace doctor log inset
                if cy + log_h >= vp_y0 && cy <= vp_y1 {
                    fill_rounded_rect(surf, bx0, cy, inner_w, log_h, r10, pal.tok.card2);
                    stroke_rounded_rect(surf, bx0, cy, inner_w, log_h, r10, px1, pal.tok.border);
                    let lpad = px_i(10, scale);
                    let lmet = text.layout_line("Ag", 11.0, scale, FontRole::Mono);
                    let llh = (lmet.line_height_phys + px_i(3, scale)).max(px_i(16, scale));
                    let mut ly = cy + lpad;
                    for line in &state.doctor_log {
                        if ly + llh > cy + log_h - lpad {
                            break;
                        }
                        if ly + llh >= vp_y0 && ly <= vp_y1 {
                            let trimmed = line.trim_start();
                            let lcol = if trimmed.starts_with("PROBLEM") || trimmed.starts_with("FAIL") {
                                pal.bad_fg
                            } else if trimmed.starts_with("UNKNOWN") || trimmed.starts_with("KNOWN") {
                                pal.warn_fg
                            } else if trimmed.starts_with("OK") {
                                pal.good_fg
                            } else {
                                pal.tok.text
                            };
                            surf.draw_text(
                                text,
                                bx0 + lpad,
                                ly + lmet.ascent_phys,
                                bx0 + inner_w - lpad,
                                line,
                                11.0,
                                scale,
                                FontRole::Mono,
                                lcol,
                            );
                        }
                        ly += llh;
                    }
                }
                y += c1_h + gap;

                // Card 2: Opt-In Background Watchdog (with C6 full-pill toggle switch!)
                let wd_sev = if state.watchdog_enabled() {
                    CheckSeverity::Pass
                } else {
                    CheckSeverity::Info
                };
                let wd_title = crate::i18n::tr(
                    "Opt-In Background Watchdog (0 MB Idle RAM via Systemd Timer)",
                );
                let hdr2_h = measure_card_header_h(
                    text,
                    wd_title,
                    wd_sev,
                    &[],
                    inner_w,
                    scale,
                );
                let tog_w = px_i(42, scale);
                let tog_h = px_i(22, scale);
                let tog_lbl = crate::i18n::tr(
                    "Enable background System Check timer (every 2-3 hours; skips fullscreen games)",
                );
                let tog_text_w = (inner_w - tog_w - px_i(10, scale)).max(80);
                let tog_th = measure_wrapped_height(
                    text,
                    tog_lbl,
                    tog_text_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let chk_h = px_i(26, scale).max(tog_th);
                let mode_lbl = crate::i18n::tr("Watchdog mode:");
                let lbl_w = text
                    .layout_line(mode_lbl, 12.0, scale, FontRole::UiRegular)
                    .width_phys
                    + px_i(10, scale);
                let max_mode_w = WATCHDOG_MODES
                    .iter()
                    .map(|(_, v)| {
                        text.layout_line(crate::i18n::tr(v), 12.0, scale, FontRole::UiRegular)
                            .width_phys
                    })
                    .max()
                    .unwrap_or(0)
                    + px_i(40, scale);
                let cmb_h = px_i(32, scale);
                let cmb_wraps = lbl_w + max_mode_w > inner_w && lbl_w + px_i(180, scale) > inner_w;
                let lbl_line_h = text
                    .layout_line("Ag", 12.0, scale, FontRole::UiRegular)
                    .line_height_phys;
                let cmb_row_h = if cmb_wraps {
                    lbl_line_h + px_i(6, scale) + cmb_h
                } else {
                    cmb_h
                };
                let hist_h = measure_wrapped_height(
                    text,
                    &state.history_text,
                    inner_w,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                );
                let c2_h = card_pad_y * 2
                    + hdr2_h
                    + card_gap
                    + chk_h
                    + card_gap
                    + cmb_row_h
                    + card_gap
                    + hist_h;
                if y + c2_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c2_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    wd_title,
                    wd_sev,
                    &[],
                    vp_y0,
                    vp_y1,
                ) + card_gap;

                // Full-pill Toggle Switch row
                let checked = state.watchdog_enabled();
                let bmet = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular);
                if cy + chk_h >= vp_y0 && cy <= vp_y1 {
                    draw_toggle_switch(surf, bx0, cy + (chk_h - tog_h) / 2, tog_w, tog_h, checked, &pal.tok);
                    let ty_text = cy + ((chk_h - tog_th) / 2).max(0);
                    draw_wrapped_block(
                        surf,
                        text,
                        tog_lbl,
                        bx0 + tog_w + px_i(10, scale),
                        ty_text,
                        tog_text_w,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.tok.text,
                        vp_y0,
                        vp_y1,
                    );
                }
                push_clipped_hit(
                    &mut state.hits,
                    HitId::ToggleWatchdog,
                    Rect::new(bx0, cy, inner_w, chk_h),
                    true,
                    vp_y0,
                    vp_y1,
                );
                cy += chk_h + card_gap;

                // Watchdog mode combobox (10 lpx Code C input)
                let cur_mode_label = WATCHDOG_MODES
                    .iter()
                    .find(|(k, _)| *k == state.watchdog_mode())
                    .map(|(_, v)| crate::i18n::tr(v))
                    .unwrap_or_else(|| crate::i18n::tr(WATCHDOG_MODES[0].1));
                let (cmb_x, cmb_y, cmb_w) = if cmb_wraps {
                    (
                        bx0,
                        cy + lbl_line_h + px_i(6, scale),
                        px_i(330, scale).max(max_mode_w).min(inner_w),
                    )
                } else {
                    (
                        bx0 + lbl_w,
                        cy,
                        px_i(330, scale)
                            .max(max_mode_w)
                            .min((inner_w - lbl_w).max(160)),
                    )
                };
                let cmb_hov = state.hover_hit == Some(HitId::WatchdogCombo);
                if cy + cmb_row_h >= vp_y0 && cy <= vp_y1 {
                    let lbl_y = if cmb_wraps {
                        cy + bmet.ascent_phys
                    } else {
                        cy + (cmb_h + bmet.ascent_phys - bmet.descent_phys) / 2
                    };
                    surf.draw_text(
                        text,
                        bx0,
                        lbl_y,
                        bx0 + inner_w,
                        mode_lbl,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.tok.muted,
                    );
                    let c_bg = if cmb_hov { pal.tok.hover } else { pal.tok.card2 };
                    let c_bdr = if state.watchdog_combo_open {
                        pal.tok.accent
                    } else if cmb_hov {
                        pal.tok.border_strong
                    } else {
                        pal.tok.border
                    };
                    fill_rounded_rect(surf, cmb_x, cmb_y, cmb_w, cmb_h, r10, c_bg);
                    stroke_rounded_rect(surf, cmb_x, cmb_y, cmb_w, cmb_h, r10, px1, c_bdr);
                    surf.draw_text(
                        text,
                        cmb_x + px_i(12, scale),
                        cmb_y + (cmb_h + bmet.ascent_phys - bmet.descent_phys) / 2,
                        cmb_x + cmb_w - px_i(24, scale),
                        cur_mode_label,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.tok.text,
                    );
                    let ax = cmb_x + cmb_w - px_i(16, scale);
                    let ay = cmb_y + cmb_h / 2 - px_i(2, scale);
                    draw_line_aa(
                        surf,
                        ax as f32,
                        ay as f32,
                        (ax + px_i(4, scale)) as f32,
                        (ay + px_i(4, scale)) as f32,
                        (scale * 1.2).max(1.0),
                        pal.tok.muted,
                    );
                    draw_line_aa(
                        surf,
                        (ax + px_i(4, scale)) as f32,
                        (ay + px_i(4, scale)) as f32,
                        (ax + px_i(8, scale)) as f32,
                        ay as f32,
                        (scale * 1.2).max(1.0),
                        pal.tok.muted,
                    );
                }
                state.combo_rect = Rect::new(cmb_x, cmb_y, cmb_w, cmb_h);
                push_clipped_hit(
                    &mut state.hits,
                    HitId::WatchdogCombo,
                    state.combo_rect,
                    true,
                    vp_y0,
                    vp_y1,
                );
                cy += cmb_row_h + card_gap;

                draw_wrapped_block(
                    surf,
                    text,
                    &state.history_text,
                    bx0,
                    cy,
                    inner_w,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.muted,
                    vp_y0,
                    vp_y1,
                );
                y += c2_h + gap;

                // Card 3: Privacy-Scrubbed Support Report
                let sup_title = crate::i18n::tr("Privacy-Scrubbed Support Report");
                let btns3 = [
                    CardBtn {
                        id: HitId::CopyReport,
                        label: crate::i18n::tr("Copy Support Report"),
                        kind: BtnKind::Primary,
                        enabled: true,
                    },
                    CardBtn {
                        id: HitId::SaveReport,
                        label: crate::i18n::tr("Save Support Report (.txt)…"),
                        kind: BtnKind::Secondary,
                        enabled: true,
                    },
                ];
                let hdr3_h = measure_card_header_h(
                    text,
                    sup_title,
                    CheckSeverity::Info,
                    &btns3,
                    inner_w,
                    scale,
                );
                let note_txt = crate::i18n::tr(
                    "Automatically removes username, home path, hostname, LAN/host IPs, MACs, serials, UUIDs, and tokens.",
                );
                let note_h = measure_wrapped_height(
                    text,
                    note_txt,
                    inner_w,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                );
                let c3_h = card_pad_y * 2 + hdr3_h + card_gap + note_h;
                if y + c3_h >= vp_y0 && y <= vp_y1 {
                    draw_card(surf, content_x, y, content_w, c3_h, scale, &pal.tok);
                }
                let mut cy = y + card_pad_y;
                cy += draw_card_header(
                    surf,
                    text,
                    &pal,
                    scale,
                    &mut state.hits,
                    state.hover_hit,
                    bx0,
                    cy,
                    inner_w,
                    sup_title,
                    CheckSeverity::Info,
                    &btns3,
                    vp_y0,
                    vp_y1,
                ) + card_gap;
                draw_wrapped_block(
                    surf,
                    text,
                    note_txt,
                    bx0,
                    cy,
                    inner_w,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.tok.muted,
                    vp_y0,
                    vp_y1,
                );
                y += c3_h + gap;
            }
        }
    }

    // Track total scrollable content height & clamp scroll
    let total_content_h = (y + scroll - vp_y0) + pad_y;
    state.content_h = total_content_h;
    let max_scroll = (total_content_h - state.viewport_h).max(0);
    if state.current_scroll() > max_scroll {
        state.set_current_scroll(max_scroll);
    }

    // Modern slim pill vertical scrollbar
    let sb_x = win_w - scroll_bar_w;
    let min_hit_w = (14.0 * scale).round() as i32;
    state.page_sb = VScrollbar::compute(
        sb_x,
        vp_y0,
        scroll_bar_w,
        state.viewport_h,
        state.viewport_h,
        total_content_h,
        state.current_scroll(),
        px_i(28, scale),
        min_hit_w,
    );
    if let Some(sb) = state.page_sb {
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.tok.canvas);
        let thumb_col = if state.sb_drag.is_some() {
            pal.tok.accent
        } else if state.hover_hit == Some(HitId::PageScrollbar) {
            pal.tok.border_strong
        } else {
            pal.tok.border
        };
        let tw = (sb.track_w - px_i(4, scale)).max(4);
        let tr = ModernTokens::radius_px(pal.tok.r_pill, tw, sb.thumb_h, scale);
        fill_rounded_rect(surf, sb.track_x + px_i(2, scale), sb.thumb_y, tw, sb.thumb_h, tr, thumb_col);
        state.hits.push(HitZone {
            id: HitId::PageScrollbar,
            rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
            enabled: true,
        });
    }

    // Repaint pinned gate banner on top so scrolled content never bleeds behind it
    if let Some(ref why) = state.gate_reason {
        let why_tr = crate::i18n::safety_tr(why);
        let gpad_x = px_i(14, scale);
        let gpad_y = px_i(8, scale);
        let gmargin = px_i(10, scale);
        let gw = (main_w - gmargin * 2).max(120);
        let gh_text = measure_wrapped_height(
            text,
            &why_tr,
            (gw - gpad_x * 2).max(80),
            11.5,
            scale,
            FontRole::UiRegular,
        );
        let gh = gh_text + gpad_y * 2;
        surf.fill_rect(main_x, 0, main_w, top_y, pal.tok.canvas);
        fill_rounded_rect(surf, main_x + gmargin, gmargin, gw, gh, r12, pal.gate_bg);
        stroke_rounded_rect(
            surf,
            main_x + gmargin,
            gmargin,
            gw,
            gh,
            r12,
            px1,
            pal.gate_border,
        );
        draw_wrapped_block(
            surf,
            text,
            &why_tr,
            main_x + gmargin + gpad_x,
            gmargin + gpad_y,
            (gw - gpad_x * 2).max(80),
            11.5,
            scale,
            FontRole::UiRegular,
            pal.tok.text,
            0,
            top_y,
        );
    }

    // Dropdown overlay for Watchdog mode combobox (if open)
    if state.filter_mode == FilterMode::All && state.active_tab == 4 && state.watchdog_combo_open {
        let cr = state.combo_rect;
        let item_h = px_i(32, scale);
        let pad_pop = px_i(4, scale);
        let pop_h = item_h * (WATCHDOG_MODES.len() as i32) + pad_pop * 2;
        let pop_y = if cr.y + cr.h + pop_h + px_i(4, scale) <= win_h {
            cr.y + cr.h + px_i(4, scale)
        } else {
            (cr.y - pop_h - px_i(4, scale)).max(0)
        };
        fill_rounded_rect(surf, cr.x, pop_y, cr.w, pop_h, r10, pal.tok.card);
        stroke_rounded_rect(surf, cr.x, pop_y, cr.w, pop_h, r10, px1, pal.tok.border_strong);
        let bmet = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular);
        let r_item = px_i(7, scale);
        for (idx, (val, label)) in WATCHDOG_MODES.iter().enumerate() {
            let iy = pop_y + pad_pop + (idx as i32) * item_h;
            let hit_id = HitId::WatchdogChoice(idx);
            let sel = *val == state.watchdog_mode();
            let hov = state.hover_hit == Some(hit_id);
            if sel || hov {
                fill_rounded_rect(
                    surf,
                    cr.x + pad_pop,
                    iy,
                    (cr.w - pad_pop * 2).max(1),
                    item_h,
                    r_item,
                    if sel {
                        pal.tok.accent_soft
                    } else {
                        pal.tok.hover
                    },
                );
            }
            surf.draw_text(
                text,
                cr.x + px_i(12, scale),
                iy + (item_h + bmet.ascent_phys - bmet.descent_phys) / 2,
                cr.x + cr.w - px_i(10, scale),
                crate::i18n::tr(label),
                12.0,
                scale,
                if sel {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                },
                pal.tok.text,
            );
            state.hits.push(HitZone {
                id: hit_id,
                rect: Rect::new(cr.x, iy, cr.w, item_h),
                enabled: true,
            });
        }
    }

    // 3. Left Sidebar (`#0c0e13` dark / `#eff1f6` light) painted last for crisp edge
    surf.fill_rect(0, 0, sb_w, win_h, pal.tok.sidebar);
    surf.fill_rect(sb_w - px1, 0, px1, win_h, pal.tok.border);

    let sb_pad_x = px_i(12, scale);
    let sb_top = px_i(16, scale);
    let brand_sz = px_i(30, scale);
    draw_brand_icon(surf, sb_pad_x, sb_top, brand_sz, &pal.tok);
    let btitle_met = text.layout_line("Ag", 14.0, scale, FontRole::UiBold);
    let bsub_met = text.layout_line("Ag", 10.5, scale, FontRole::UiRegular);
    let tx_brand = sb_pad_x + brand_sz + px_i(10, scale);
    surf.draw_text(
        text,
        tx_brand,
        sb_top + btitle_met.ascent_phys,
        sb_w - sb_pad_x,
        crate::i18n::tr(DISPLAY_NAME),
        14.0,
        scale,
        FontRole::UiBold,
        pal.tok.text,
    );
    surf.draw_text(
        text,
        tx_brand,
        sb_top + btitle_met.line_height_phys + bsub_met.ascent_phys,
        sb_w - sb_pad_x,
        crate::i18n::tr("Health Diagnostics"),
        10.5,
        scale,
        FontRole::UiRegular,
        pal.tok.muted,
    );

    let nav_y0 = sb_top + brand_sz + px_i(18, scale);
    let nav_item_h = px_i(40, scale);
    let nav_gap = px_i(5, scale);
    let nav_w = sb_w - sb_pad_x * 2;
    let nav_icon_sz = px_i(17, scale);
    let nav_r = px_i(pal.tok.r_tile, scale);
    let bar_w = px_i(pal.tok.accent_bar_w, scale);
    let bar_h = px_i(20, scale);
    let dot_d = px_i(7, scale);

    for (idx, label) in TABS.iter().enumerate() {
        let ny = nav_y0 + (idx as i32) * (nav_item_h + nav_gap);
        let is_sel = idx == state.active_tab && state.filter_mode == FilterMode::All;
        let is_hov = state.hover_hit == Some(HitId::Tab(idx));
        if is_sel {
            fill_rounded_rect(surf, sb_pad_x, ny, nav_w, nav_item_h, nav_r, pal.tok.accent_soft);
            stroke_rounded_rect(
                surf,
                sb_pad_x,
                ny,
                nav_w,
                nav_item_h,
                nav_r,
                px1,
                pal.nav_sel_border,
            );
            // Crisp 4 lpx left accent indicator bar
            let br = bar_w / 2;
            fill_rounded_rect(
                surf,
                sb_pad_x + px_i(3, scale),
                ny + (nav_item_h - bar_h) / 2,
                bar_w,
                bar_h,
                br,
                pal.tok.accent,
            );
        } else if is_hov {
            fill_rounded_rect(surf, sb_pad_x, ny, nav_w, nav_item_h, nav_r, pal.tok.hover);
        }
        let icon_col = if is_sel {
            pal.tok.accent
        } else {
            pal.tok.muted
        };
        let fg = pal.tok.text;
        let role = if is_sel {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let nav_met = text.layout_line("Ag", 12.0, scale, role);
        let ix = sb_pad_x + px_i(13, scale);
        let iy = ny + (nav_item_h - nav_icon_sz) / 2;
        draw_nav_icon(surf, icons, idx, ix, iy, nav_icon_sz, icon_col);
        let dot_x = sb_pad_x + nav_w - px_i(12, scale) - dot_d;
        surf.draw_text(
            text,
            ix + nav_icon_sz + px_i(9, scale),
            ny + (nav_item_h + nav_met.ascent_phys - nav_met.descent_phys) / 2,
            dot_x - px_i(6, scale),
            crate::i18n::tr(label),
            12.0,
            scale,
            role,
            fg,
        );
        // Live per-tab status dot on right edge of sidebar item
        let tsev = if idx == STRESS_TAB {
            state.stress.nav_severity()
        } else if idx == CHECKUP_TAB {
            state.checkup.nav_severity()
        } else {
            tab_severity(&diag_items, idx)
        };
        let dcol = pal.severity_dot(tsev);
        fill_rounded_rect(
            surf,
            dot_x,
            ny + (nav_item_h - dot_d) / 2,
            dot_d,
            dot_d,
            dot_d / 2,
            dcol,
        );
        state.hits.push(HitZone {
            id: HitId::Tab(idx),
            rect: Rect::new(sb_pad_x, ny, nav_w, nav_item_h),
            enabled: true,
        });
    }

    // Bottom Run Check Again full-pill primary button
    let run_label = if state.scans_inflight > 0 {
        crate::i18n::tr("Scanning…")
    } else {
        crate::i18n::tr("Run Check Again")
    };
    let run_h = px_i(34, scale);
    let run_y = win_h - px_i(16, scale) - run_h;
    draw_pill_button(
        surf,
        text,
        &pal,
        scale,
        &mut state.hits,
        state.hover_hit,
        HitId::RunAllChecks,
        run_label,
        sb_pad_x,
        run_y,
        nav_w,
        run_h,
        BtnKind::Primary,
        state.scans_inflight == 0,
        0,
        win_h,
    );
}

/// Screenshot mode: grow the surface to the whole page height, render, save, restore.
fn shot_full_page(
    conn: &RustConnection,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    scale: f32,
    path: &Path,
) {
    let (w, h) = (surf.width(), surf.height());
    state.set_current_scroll(0);
    render_frame(surf, text, icons, state, scale);
    let full_h = ((state.viewport_y0 + state.content_h) as u32).max(h);
    surf.ensure_size(conn, w, full_h);
    render_frame(surf, text, icons, state, scale);
    let _ = surf.save_png(path);
    surf.ensure_size(conn, w, h);
}

fn hit_test(hits: &[HitZone], x: i32, y: i32) -> Option<HitId> {
    for hz in hits.iter().rev() {
        if hz.enabled && hz.rect.contains(x, y) {
            return Some(hz.id);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Main GUI Runner (Single-Instance + Zero-Flicker + Self-Pipe Event Loop)
// ---------------------------------------------------------------------------

pub fn run_gui(initial_tab: usize, shot_dir: Option<&Path>) -> i32 {
    crate::i18n::reload();
    shm_surface::configure_glibc_allocator();
    let sock = ipc::socket_path(APP, false);
    let _instance_lock = if shot_dir.is_none() {
        if matches!(
            ipc::ask(&sock, "SHOW", Duration::from_millis(600)),
            AskResult::Reply(_)
        ) {
            return 0;
        }
        match ipc::InstanceLock::acquire_app(APP).ok().flatten() {
            Some(l) => Some(l),
            None => {
                return if ipc::hand_over(
                    &sock,
                    "SHOW",
                    Duration::from_secs(8),
                    Duration::from_millis(400),
                )
                .is_some()
                {
                    0
                } else {
                    1
                };
            }
        }
    } else {
        None
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: cannot connect to X11 display: {e}");
            return 1;
        }
    };

    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let def_w = px_i(1040, scale) as u32;
    let def_h = px_i(660, scale) as u32;
    let min_w = px_i(760, scale) as u32;
    let min_h = px_i(520, scale) as u32;

    let geom_store = WindowGeomStore::for_app(CFG_APP).ok();
    let init_geom = if shot_dir.is_some() {
        SavedGeom::new(40, 40, def_w, def_h, false, scale)
    } else {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", scale))
            .unwrap_or_else(|| SavedGeom::new(120, 80, def_w, def_h, false, scale))
    };
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn,
        screen_num,
        init_geom.x,
        init_geom.y,
        init_geom.w,
        init_geom.h,
        min_w,
        min_h,
    );

    let event_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::PROPERTY_CHANGE;

    let win = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        event_mask,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{APP}: create window failed: {e}");
            return 1;
        }
    };
    window_geom::set_window_title(&conn, win.window, crate::i18n::tr(DISPLAY_NAME));
    window_geom::set_wm_class(&conn, win.window, APP, APP);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("{APP}: failed to initialize text engine");
            return 1;
        }
    };
    let mut icons = IconLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clipboard = ClipboardManager::new(&conn).ok();
    let pkeys = PhysicalKeys::from_connection(&conn);

    // Self-pipe for waking poll() immediately from worker threads. Both ends stay open until
    // the process exits: a worker still finishing a scan must never write into a closed (and
    // possibly reused) fd number.
    let wake_pair = owned_pipe();
    let wake_rd = wake_pair.as_ref().map_or(-1, |(r, _)| r.as_raw_fd());
    let wake_wr = wake_pair.as_ref().map_or(-1, |(_, w)| w.as_raw_fd());
    if let Some(pair) = wake_pair {
        std::mem::forget(pair);
    }

    // Clean SIGTERM / SIGINT / SIGHUP: self-pipe first so no signal is missed while idle.
    let sig_pipe = owned_pipe();
    if let Some((_, ref w)) = sig_pipe {
        SIG_PIPE_W.store(w.as_raw_fd(), Ordering::Relaxed);
    }
    unsafe {
        let handler = on_sig_stop as *const () as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, handler);
    }

    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    let mut state = AppState::new(initial_tab);

    // Paint initial frame BEFORE mapping window (zero white flash!)
    render_frame(&mut surf, &mut text, &mut icons, &mut state, scale);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut ipc_server = if shot_dir.is_none() {
        LineServer::bind(&sock).ok().flatten()
    } else {
        None
    };

    // Kick off all 5 diagnostic tab scans asynchronously off the UI thread
    launch_all_scans(&mut state, &tx, wake_wr);

    let mut theme_sig = config::signature(&theme::theme_file());
    let mut fonts_sig = config::signature(&theme::fonts_file());
    let mut cfg_sig = config::signature(&settings::settings_path());
    let mut locale_sig = config::signature(&nfua_common_rs::i18n::locale_file());
    let mut last_cfg_check = Instant::now();
    // Theme, fonts, locale and settings changes arrive through inotify (zero idle wakeups); the
    // 1 s signature poll is only the fallback when inotify is unavailable.
    let (watch_list, watch_complete) = split_watch_targets(
        &[
            theme::theme_file(),
            theme::fonts_file(),
            settings::settings_path(),
            nfua_common_rs::i18n::locale_file(),
        ],
        safety::can_write_config,
    );
    let mut cfg_watch = if watch_list.is_empty() {
        None
    } else {
        FileWatcher::new(&watch_list).ok()
    };
    // Keep the fallback poll while any file is unwatched.
    let watch_all = watch_complete && cfg_watch.is_some();
    let mut cfg_changed = false;
    let mut dirty = true;
    let shot_deadline = Instant::now() + Duration::from_secs(12);
    let mut visible = true;
    let key_table = settings::key_table();

    while !state.closing {
        if SIG_STOP.load(Ordering::Relaxed) {
            break;
        }
        // 1. Drain worker messages
        while let Ok(msg) = rx.try_recv() {
            match msg {
                WorkerMsg::Esports(gen, rep) => state.apply_esports(gen, rep),
                WorkerMsg::Tab1(gen, p, h, e) => state.apply_tab1(gen, p, h, e),
                WorkerMsg::Tab2(gen, gd) => state.apply_tab2(gen, gd),
                WorkerMsg::Tab3(gen, an) => state.apply_tab3(gen, an),
                WorkerMsg::Tab4(gen, sm) => state.apply_tab4(gen, sm),
                WorkerMsg::Tab5(gen, sh) => state.apply_tab5(gen, sh),
                WorkerMsg::RamProgress(cur, tot) => {
                    state.ram_prog_cur = cur;
                    state.ram_prog_max = tot.max(1);
                }
                WorkerMsg::StressTick => state.stress.tick(),
                WorkerMsg::Checkup(ev) => state.checkup.on_event(ev),
                WorkerMsg::CheckupDone(rep) => state.checkup.on_finished(*rep),
                WorkerMsg::RamDone(res) => {
                    state.ram_running = false;
                    state.ram_test_text = crate::i18n::format_ram_test_result_ui(&res);
                    state.ram_res = Some(res);
                }
                WorkerMsg::VramDone(res) => {
                    state.vram_running = false;
                    state.vram_test_text = crate::i18n::format_vram_test_result_ui(&res);
                    state.vram_res = Some(res);
                }
                WorkerMsg::ActionDone(kind, res) => {
                    state.action_inflight = false;
                    let light = state.effective_light();
                    render_frame(&mut surf, &mut text, &mut icons, &mut state, scale);
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                    let mut repaint = || {
                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                    };
                    let msg_tr = crate::i18n::action_msg_tr(&res.message);
                    show_info_modal(
                        &conn,
                        screen_num,
                        win.window,
                        &mut text,
                        scale,
                        light,
                        if res.ok {
                            crate::i18n::tr("Action Completed")
                        } else {
                            crate::i18n::tr("System Check")
                        },
                        &msg_tr,
                        &mut repaint,
                    );
                    if kind == "restart_audio" {
                        launch_tab3(&mut state, &tx, wake_wr, false);
                    } else if kind == "flush_dns" {
                        launch_tab3(&mut state, &tx, wake_wr, true);
                    } else if kind == "restart_shell" {
                        launch_tab5(&mut state, &tx, wake_wr);
                    }
                }
            }
            dirty = true;
        }

        // Automated 200% HiDPI screenshot mode (`--shot-dir`)
        if let Some(dir) = shot_dir {
            if state.scans_inflight == 0 || Instant::now() >= shot_deadline {
                let mode_tag = if state.effective_light() {
                    "light"
                } else {
                    "dark"
                };
                let _ = std::fs::create_dir_all(dir);
                state.filter_mode = FilterMode::All;
                for tab in 0..TABS.len() {
                    state.active_tab = tab;
                    state.scroll_y[tab] = 0;
                    render_frame(&mut surf, &mut text, &mut icons, &mut state, scale);
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                    let out_png = dir.join(format!("rs_{mode_tag}_tab{tab}.png"));
                    let _ = surf.save_png(&out_png);
                }
                // Stress tab: full-page idle view, then a real (sandbox-capped when gated)
                // CPU run captured mid-run, then its final result.
                state.set_tab(STRESS_TAB);
                let full = |surf: &mut ShmSurface, text: &mut TextEngine, icons: &mut IconLoader, state: &mut AppState, name: String| {
                    shot_full_page(&conn, surf, text, icons, state, scale, &dir.join(name));
                };
                full(&mut surf, &mut text, &mut icons, &mut state, format!("rs_{mode_tag}_stress_idle.png"));
                state.stress.start(None);
                let t0 = Instant::now();
                while state.stress.running() && t0.elapsed() < Duration::from_millis(2600) {
                    std::thread::sleep(Duration::from_millis(100));
                    state.stress.tick();
                }
                full(&mut surf, &mut text, &mut icons, &mut state, format!("rs_{mode_tag}_stress_running.png"));
                state.stress.shutdown("Stopped by user");
                full(&mut surf, &mut text, &mut icons, &mut state, format!("rs_{mode_tag}_stress_done.png"));
                // Full PC Checkup: idle view, then a real (sandbox-capped when gated) quick run.
                state.set_tab(CHECKUP_TAB);
                full(&mut surf, &mut text, &mut icons, &mut state, format!("rs_{mode_tag}_checkup_idle.png"));
                state.checkup.quick = true;
                state.checkup.run_blocking();
                full(&mut surf, &mut text, &mut icons, &mut state, format!("rs_{mode_tag}_checkup_done.png"));
                break;
            }
        }

        // 2. Poll IPC commands
        if let Some(ref mut srv) = ipc_server {
            let mut should_quit = false;
            let mut should_raise = false;
            srv.poll_once(|line, peer_pid| {
                if line == "SHOW" {
                    should_raise = true;
                    return Some("OK".into());
                }
                if line == "QUIT" {
                    should_quit = true;
                    return Some("OK".into());
                }
                if line.starts_with("SET ")
                    || line.starts_with("SETMANY ")
                    || line.starts_with("DO ")
                {
                    if let Some(why) = safety::gate(false).or_else(|| safety::gate_pid(peer_pid)) {
                        return Some(format!("ERR {why}"));
                    }
                }
                if line == "STATUS" {
                    let mut st = Map::new();
                    st.insert("running".into(), json!(true));
                    st.insert("pid".into(), json!(std::process::id()));
                    st.insert("visible".into(), json!(visible));
                    st.insert("tab".into(), json!(state.active_tab));
                    st.insert("watchdog_enabled".into(), json!(state.watchdog_enabled()));
                    st.insert("watchdog_mode".into(), json!(state.watchdog_mode()));
                    st.insert("timer".into(), json!(watchdog::timer_status()));
                    let tfields = theme::status_fields(ThemeTarget::Apps);
                    for (k, v) in tfields {
                        st.insert(k, v);
                    }
                    st.insert(
                        "theme_setting".into(),
                        state
                            .cfg
                            .get("theme")
                            .cloned()
                            .unwrap_or_else(|| json!("follow")),
                    );
                    st.insert("settings".into(), Value::Object(state.cfg.clone()));
                    return serde_json::to_string(&Value::Object(st)).ok();
                }
                let cfg_snap = state.cfg.clone();
                cli::serve_hook(
                    line,
                    &key_table,
                    || cfg_snap.clone(),
                    |k, v| {
                        let mut ch = Map::new();
                        ch.insert(k.to_string(), v.clone());
                        settings::save(&ch)?;
                        state.cfg.insert(k.to_string(), v);
                        dirty = true;
                        Ok(())
                    },
                    || {
                        let mut m = Map::new();
                        m.insert("visible".into(), json!(visible));
                        m.insert("tab".into(), json!(state.active_tab));
                        m
                    },
                )
            });
            if should_raise {
                visible = true;
                window_geom::raise_and_activate(&conn, win.root, win.window);
                dirty = true;
            }
            if should_quit {
                state.closing = true;
                break;
            }
        }

        // 3. Hot-reload theme / fonts / locale / settings (inotify, or the fallback poll)
        if let Some(ref mut w) = cfg_watch {
            if !w.drain_changes().is_empty() {
                cfg_changed = true;
            }
        }
        if cfg_changed
            || (!watch_all
                && last_cfg_check.elapsed() >= Duration::from_millis(CFG_POLL_MS))
        {
            cfg_changed = false;
            last_cfg_check = Instant::now();
            let ts = config::signature(&theme::theme_file());
            let fsig = config::signature(&theme::fonts_file());
            let cs = config::signature(&settings::settings_path());
            let lsig = config::signature(&nfua_common_rs::i18n::locale_file());
            if ts != theme_sig || fsig != fonts_sig || cs != cfg_sig || lsig != locale_sig {
                theme_sig = ts;
                fonts_sig = fsig;
                cfg_sig = cs;
                if lsig != locale_sig {
                    locale_sig = lsig;
                    crate::i18n::reload();
                    window_geom::set_window_title(
                        &conn,
                        win.window,
                        crate::i18n::tr(DISPLAY_NAME),
                    );
                    state.retranslate_cached();
                }
                state.cfg = settings::load();
                text.reload_smoothing();
                dirty = true;
            }
        }

        // 4. Render if dirty
        if dirty {
            render_frame(&mut surf, &mut text, &mut icons, &mut state, scale);
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            dirty = false;
        }

        // 5. Drain X11 events
        let mut had_x_ev = false;
        let mut last_motion: Option<(i32, i32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            had_x_ev = true;
            match ev {
                Event::Expose(e) => {
                    if e.count == 0 {
                        dirty = true;
                    }
                }
                Event::ConfigureNotify(e) => {
                    let nw = (e.width as u32).max(1);
                    let nh = (e.height as u32).max(1);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::UnmapNotify(_) => {
                    visible = false;
                }
                Event::MapNotify(_) => {
                    visible = true;
                    dirty = true;
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == win.wm_protocols
                        && cm.data.as_data32()[0] == win.wm_delete_window
                    {
                        state.closing = true;
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref clip) = clipboard {
                        clip.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(ev) => {
                    if let Some(ref mut clip) = clipboard {
                        clip.handle_selection_clear(&ev);
                    }
                }
                Event::MotionNotify(m) => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if let (Some(grab), Some(sb)) = (state.sb_drag, state.page_sb) {
                        let ns = sb.drag_scroll(my, grab);
                        if ns != state.current_scroll() {
                            state.set_current_scroll(ns);
                            dirty = true;
                        }
                    } else {
                        last_motion = Some((mx, my));
                    }
                }
                Event::LeaveNotify(_) => {
                    if state.sb_drag.is_none() && state.hover_hit.is_some() {
                        state.hover_hit = None;
                        cursors.set(&conn, win.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    if state.sb_drag.take().is_some() {
                        state.hover_hit = hit_test(&state.hits, br.event_x as i32, br.event_y as i32);
                        dirty = true;
                    }
                    // Stress controls fire on release over the control they were pressed
                    // on; releasing anywhere else cancels (drag-off).
                    if let Some(pressed) = state.stress.pressed.take() {
                        let over = hit_test(&state.hits, br.event_x as i32, br.event_y as i32);
                        if over == Some(pressed) && state.stress.click(pressed) {
                            let tx2 = tx.clone();
                            state.stress.start(Some(Box::new(move || {
                                let _ = tx2.send(WorkerMsg::StressTick);
                                wake_pipe(wake_wr);
                            })));
                        }
                        dirty = true;
                    }
                    // Checkup controls: same press-and-release-on-the-same-control rule.
                    if let Some(pressed) = state.checkup.pressed.take() {
                        let over = hit_test(&state.hits, br.event_x as i32, br.event_y as i32);
                        if over == Some(pressed) {
                            match state.checkup.click(pressed) {
                                checkup_ui::CheckupAction::Start => state.checkup.start(&tx, wake_wr),
                                checkup_ui::CheckupAction::Open(crate::checkup::Jump::Tab(t)) => {
                                    state.set_tab(t);
                                }
                                checkup_ui::CheckupAction::Open(crate::checkup::Jump::Settings(args)) => {
                                    state.checkup.message = checkup_ui::open_settings(args).err();
                                }
                                checkup_ui::CheckupAction::None => {}
                            }
                        }
                        dirty = true;
                    }
                    // Main-tab fix/action buttons: fire strictly on matching release (drag-off cancels).
                    if let Some(pressed) = state.pressed_hit.take() {
                        let over = hit_test(&state.hits, br.event_x as i32, br.event_y as i32);
                        if over == Some(pressed) {
                            handle_click(
                                pressed,
                                br.event_y as i32,
                                &conn,
                                screen_num,
                                win.window,
                                win.gc,
                                win.depth,
                                &surf,
                                &mut text,
                                &mut state,
                                scale,
                                &tx,
                                wake_wr,
                                clipboard.as_mut(),
                            );
                        }
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        let step = px_i(32, scale);
                        let max_sc = (state.content_h - state.viewport_h).max(0);
                        let cur = state.current_scroll();
                        let next = (cur - dir * step).clamp(0, max_sc);
                        if next != cur {
                            state.set_current_scroll(next);
                            dirty = true;
                        }
                    } else if bp.detail == 1 {
                        let px = bp.event_x as i32;
                        let py = bp.event_y as i32;
                        if let Some(sb) = state.page_sb {
                            if let Some((grab, jump)) = sb.on_press(px, py) {
                                state.sb_drag = Some(grab);
                                state.hover_hit = Some(HitId::PageScrollbar);
                                if let Some(ns) = jump {
                                    state.set_current_scroll(ns);
                                }
                                dirty = true;
                                continue;
                            }
                        }
                        let hit = hit_test(&state.hits, px, py);
                        if state.watchdog_combo_open
                            && !matches!(hit, Some(HitId::WatchdogChoice(_) | HitId::WatchdogCombo))
                        {
                            state.watchdog_combo_open = false;
                            dirty = true;
                        }
                        if let Some(hid) = hit.filter(|h| stress_ui::is_mouseup_hit(*h)) {
                            state.stress.pressed = Some(hid);
                            dirty = true;
                        } else if let Some(hid) = hit.filter(|h| checkup_ui::is_mouseup_hit(*h)) {
                            state.checkup.pressed = Some(hid);
                            dirty = true;
                        } else if let Some(hid) = hit.filter(|h| is_main_mouseup_hit(*h)) {
                            state.pressed_hit = Some(hid);
                            dirty = true;
                        } else if let Some(hid) = hit {
                            state.pressed_hit = None;
                            handle_click(
                                hid,
                                py,
                                &conn,
                                screen_num,
                                win.window,
                                win.gc,
                                win.depth,
                                &surf,
                                &mut text,
                                &mut state,
                                scale,
                                &tx,
                                wake_wr,
                                clipboard.as_mut(),
                            );
                            dirty = true;
                        } else if state.pressed_hit.take().is_some() {
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    let sym = pkeys.group0_keysym(kp.detail);
                    match sym {
                        XK_ESCAPE => {
                            if state.stress.running() {
                                state.stress.request_stop("Stopped by user (Esc)");
                                dirty = true;
                            } else if state.checkup.running() {
                                state.checkup.request_stop();
                                dirty = true;
                            } else if state.watchdog_combo_open {
                                state.watchdog_combo_open = false;
                                dirty = true;
                            } else if state.filter_mode != FilterMode::All {
                                state.filter_mode = FilterMode::All;
                                dirty = true;
                            }
                        }
                        XK_F1 => {
                            let light = state.effective_light();
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            };
                            let bullets = [
                                crate::i18n::tr("Processes, GPU & Gaming latency audit"),
                                crate::i18n::tr("GPU VRAM health & Display Link cable telemetry"),
                                crate::i18n::tr("Audio, Bluetooth & 4-step Network troubleshooter"),
                                crate::i18n::tr("System memory diagnostics, storage & privacy-scrubbed Support Export"),
                                crate::i18n::tr("Stress & Stability Lab: CPU, RAM, GPU and combined power burn with thermal cutoffs"),
                            ];
                            let shortcuts = [
                                (crate::i18n::tr("1 – 7"), crate::i18n::tr("Switch diagnostic tab")),
                                (crate::i18n::tr("← / → / Ctrl+Tab"), crate::i18n::tr("Switch diagnostic tab")),
                                (crate::i18n::tr("↑ / ↓ / PgUp / PgDn"), crate::i18n::tr("Scroll page")),
                                (crate::i18n::tr("Esc"), crate::i18n::tr("Stop a running stress test")),
                                (crate::i18n::tr("F5"), crate::i18n::tr("Run All Checks")),
                                ("F1", crate::i18n::tr("About System Check")),
                            ];
                            dialogs::show_about_dialog(
                                &conn,
                                screen_num,
                                win.window,
                                &mut text,
                                scale,
                                light,
                                &AboutInfo {
                                    app_name: crate::i18n::tr(DISPLAY_NAME),
                                    version: VERSION,
                                    summary: crate::i18n::tr("On-demand NFUA OS health diagnostics, hardware latency audit, and opt-in background watchdog."),
                                    bullets: &bullets,
                                    shortcuts: &shortcuts,
                                    footer: crate::i18n::tr("NFUA OS"),
                                },
                                &mut repaint,
                            );
                            dirty = true;
                        }
                        XK_F5 => {
                            if state.scans_inflight == 0 {
                                launch_all_scans(&mut state, &tx, wake_wr);
                                dirty = true;
                            }
                        }
                        XK_UP => {
                            let step = px_i(48, scale);
                            let max_sc = (state.content_h - state.viewport_h).max(0);
                            let next = (state.current_scroll() - step).clamp(0, max_sc);
                            if next != state.current_scroll() {
                                state.set_current_scroll(next);
                                dirty = true;
                            }
                        }
                        XK_DOWN => {
                            let step = px_i(48, scale);
                            let max_sc = (state.content_h - state.viewport_h).max(0);
                            let next = (state.current_scroll() + step).clamp(0, max_sc);
                            if next != state.current_scroll() {
                                state.set_current_scroll(next);
                                dirty = true;
                            }
                        }
                        XK_LEFT => {
                            if state.active_tab > 0 {
                                state.set_tab(state.active_tab - 1);
                                state.filter_mode = FilterMode::All;
                                state.watchdog_combo_open = false;
                                dirty = true;
                            }
                        }
                        XK_RIGHT => {
                            if state.active_tab + 1 < TABS.len() {
                                state.set_tab(state.active_tab + 1);
                                state.filter_mode = FilterMode::All;
                                state.watchdog_combo_open = false;
                                dirty = true;
                            }
                        }
                        XK_TAB => {
                            let shift = kp.state.contains(KeyButMask::SHIFT);
                            let next_tab = if shift {
                                (state.active_tab + TABS.len() - 1) % TABS.len()
                            } else {
                                (state.active_tab + 1) % TABS.len()
                            };
                            state.set_tab(next_tab);
                            state.filter_mode = FilterMode::All;
                            state.watchdog_combo_open = false;
                            dirty = true;
                        }
                        XK_PAGE_UP | XK_PAGE_DOWN | XK_HOME | XK_END => {
                            let max_sc = (state.content_h - state.viewport_h).max(0);
                            let step = page_step(state.viewport_h, scale);
                            let next = match sym {
                                XK_PAGE_UP => state.current_scroll() - step,
                                XK_PAGE_DOWN => state.current_scroll() + step,
                                XK_HOME => 0,
                                _ => max_sc,
                            };
                            state.set_current_scroll(next.clamp(0, max_sc));
                            dirty = true;
                        }
                        XK_RETURN | XK_SPACE => {
                            if state.active_tab == 4 && state.watchdog_combo_open {
                                state.watchdog_combo_open = false;
                                dirty = true;
                            }
                        }
                        0x0031..=0x0037 => {
                            let idx = (sym - 0x0031) as usize;
                            if idx < TABS.len() {
                                state.set_tab(idx);
                                state.filter_mode = FilterMode::All;
                                state.watchdog_combo_open = false;
                                dirty = true;
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        // Apply coalesced pointer motion once per frame (zero hover flicker!)
        if let Some((mx, my)) = last_motion {
            let next_hit = hit_test(&state.hits, mx, my);
            if next_hit != state.hover_hit {
                state.hover_hit = next_hit;
                cursors.set(
                    &conn,
                    win.window,
                    if next_hit.is_some() {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                dirty = true;
            }
        }

        if dirty || had_x_ev || state.closing {
            continue;
        }

        // 6. Block cleanly in poll(2) on X11 fd + worker wake pipe + signal pipe + config
        //    watcher + IPC server fds
        let x_fd = conn.stream().as_raw_fd();
        let mut pfds = vec![
            libc::pollfd {
                fd: x_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_rd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let sig_rd = sig_pipe.as_ref().map(|(r, _)| r.as_raw_fd());
        let watch_fd = cfg_watch.as_ref().map(FileWatcher::as_raw_fd);
        for fd in [sig_rd, watch_fd].into_iter().flatten() {
            pfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = ipc_server {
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
        let timeout_ms = idle_poll_timeout(
            shot_dir.is_some(),
            watch_all,
            sig_pipe.is_some(),
            last_cfg_check.elapsed().as_millis() as u64,
        );
        // SAFETY: `pfds` is a live, correctly sized pollfd array.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc > 0 && pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            eprintln!("{APP}: X11 connection closed");
            break;
        }
        if (pfds[1].revents & libc::POLLIN) != 0 {
            drain_pipe(wake_rd);
        }
        if let Some(fd) = sig_rd {
            if pfds.iter().any(|p| p.fd == fd && p.revents & libc::POLLIN != 0) {
                drain_pipe(fd);
            }
        }
    }
    SIG_PIPE_W.store(-1, Ordering::Relaxed);
    // Never leave a burn thread behind: stop and join before the window goes away.
    state.stress.shutdown("Stopped: window closed");
    state.checkup.shutdown();

    // Persist outer window geometry cleanly on exit (zero drift at 200% HiDPI)
    if shot_dir.is_none() {
        if let Some(ref store) = geom_store {
            if let Some((ox, oy, ow, oh)) =
                window_geom::query_outer_geometry(&conn, win.root, win.window)
            {
                let max = window_geom::is_maximized(&conn, win.window);
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, max, scale));
            }
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    drop(sig_pipe);
    0
}

#[allow(clippy::too_many_arguments)]
fn handle_click(
    hit: HitId,
    click_y: i32,
    conn: &RustConnection,
    screen_num: usize,
    win_id: u32,
    gc: u32,
    depth: u8,
    surf: &ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    scale: f32,
    tx: &mpsc::Sender<WorkerMsg>,
    wake_wr: libc::c_int,
    clipboard: Option<&mut ClipboardManager>,
) {
    let light = state.effective_light();
    let mut repaint = || {
        let _ = surf.present(conn, win_id, gc, depth);
    };
    match hit {
        HitId::Tab(idx) => {
            state.set_tab(idx);
            state.filter_mode = FilterMode::All;
            state.watchdog_combo_open = false;
        }
        HitId::Filter(mode) => {
            state.filter_mode = mode;
            state.filtered_scroll_y = 0;
            state.watchdog_combo_open = false;
        }
        HitId::HeroPill(mode) => {
            if state.filter_mode == mode {
                state.filter_mode = FilterMode::All;
            } else {
                state.filter_mode = mode;
                state.filtered_scroll_y = 0;
            }
            state.watchdog_combo_open = false;
        }
        HitId::OpenCheckTab(idx) => {
            state.set_tab(idx);
            state.filter_mode = FilterMode::All;
            state.scroll_y[state.active_tab] = 0;
            state.watchdog_combo_open = false;
        }
        HitId::RunAllChecks => {
            if state.scans_inflight == 0 {
                launch_all_scans(state, tx, wake_wr);
            }
        }
        HitId::ScanEsports => {
            launch_esports(state, tx, wake_wr);
        }
        HitId::ScanProcs => {
            launch_tab1(state, tx, wake_wr);
        }
        HitId::ProcRow(idx) => {
            if idx < state.proc_items.len() {
                state.selected_proc_row = Some(idx);
            }
        }
        HitId::CloseProc => {
            let Some(sel) = state
                .selected_proc_row
                .and_then(|i| state.proc_items.get(i).cloned())
            else {
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    crate::i18n::tr("Select a flagged process row first."),
                    &mut repaint,
                );
                return;
            };
            if let Some(why) = safety::gate(false) {
                let why_tr = crate::i18n::safety_tr(&why);
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    &why_tr,
                    &mut repaint,
                );
                return;
            }
            let prompt = crate::i18n::confirm_close_proc(&sel.name, sel.pid);
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win_id,
                text,
                scale,
                light,
                &ConfirmOpts {
                    title: crate::i18n::tr(DISPLAY_NAME),
                    heading: crate::i18n::tr("Close Cleanly (SIGTERM)"),
                    body: &prompt,
                    confirm_label: crate::i18n::tr("Close Cleanly"),
                    cancel_label: crate::i18n::tr("Cancel"),
                    danger: true,
                },
                &mut repaint,
            );
            if ok {
                let res = processes::close_cleanly(sel.pid, None, None);
                let msg_tr = crate::i18n::action_msg_tr(&res.message);
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    &msg_tr,
                    &mut repaint,
                );
                launch_tab1(state, tx, wake_wr);
            }
        }
        HitId::IgnoreProc => {
            let Some(sel) = state
                .selected_proc_row
                .and_then(|i| state.proc_items.get(i).cloned())
            else {
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    crate::i18n::tr("Select a flagged process row first."),
                    &mut repaint,
                );
                return;
            };
            match settings::add_ignore(&sel.key) {
                Ok(_) => launch_tab1(state, tx, wake_wr),
                Err(e) => {
                    let e_tr = crate::i18n::action_msg_tr(&e);
                    show_info_modal(
                        conn,
                        screen_num,
                        win_id,
                        text,
                        scale,
                        light,
                        crate::i18n::tr(DISPLAY_NAME),
                        &e_tr,
                        &mut repaint,
                    );
                }
            }
        }
        HitId::ScanGpu => {
            launch_tab2(state, tx, wake_wr);
        }
        HitId::RunVramTest => {
            if state.vram_running {
                return;
            }
            state.vram_running = true;
            state.vram_res = None;
            state.vram_test_text =
                crate::i18n::tr("Running quick VRAM pattern test…").into();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = gpu_display::run_quick_vram_test(8);
                let _ = tx.send(WorkerMsg::VramDone(res));
                wake_pipe(wake_wr);
            });
        }
        HitId::RestartAudio => {
            if state.action_inflight {
                return;
            }
            if let Some(why) = safety::gate(false) {
                let why_tr = crate::i18n::safety_tr(&why);
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    &why_tr,
                    &mut repaint,
                );
                return;
            }
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win_id,
                text,
                scale,
                light,
                &ConfirmOpts {
                    title: crate::i18n::tr(DISPLAY_NAME),
                    heading: crate::i18n::tr("Restart Audio Stack"),
                    body: crate::i18n::tr(
                        "Restart PipeWire and WirePlumber now? Active audio/calls may pause briefly.",
                    ),
                    confirm_label: crate::i18n::tr("Restart"),
                    cancel_label: crate::i18n::tr("Cancel"),
                    danger: false,
                },
                &mut repaint,
            );
            if ok {
                state.action_inflight = true;
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let res = audio_net::restart_audio_stack();
                    let _ = tx.send(WorkerMsg::ActionDone("restart_audio".into(), res));
                    wake_pipe(wake_wr);
                });
            }
        }
        HitId::ProbeNet => {
            launch_tab3(state, tx, wake_wr, true);
        }
        HitId::FlushDns => {
            if state.action_inflight {
                return;
            }
            if let Some(why) = safety::gate(false) {
                let why_tr = crate::i18n::safety_tr(&why);
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    &why_tr,
                    &mut repaint,
                );
                return;
            }
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win_id,
                text,
                scale,
                light,
                &ConfirmOpts {
                    title: crate::i18n::tr(DISPLAY_NAME),
                    heading: crate::i18n::tr("Flush DNS Cache"),
                    body: crate::i18n::tr(
                        "Clear the local DNS resolver cache now? Active lookups will re-resolve fresh addresses.",
                    ),
                    confirm_label: crate::i18n::tr("Flush DNS"),
                    cancel_label: crate::i18n::tr("Cancel"),
                    danger: false,
                },
                &mut repaint,
            );
            if ok {
                state.action_inflight = true;
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let res = audio_net::flush_dns();
                    let _ = tx.send(WorkerMsg::ActionDone("flush_dns".into(), res));
                    wake_pipe(wake_wr);
                });
            }
        }
        HitId::ScanStorageSmart => {
            launch_tab4(state, tx, wake_wr, true);
        }
        HitId::RepairPackages => {
            let res = storage_mem::repair_packages();
            let msg_tr = crate::i18n::action_msg_tr(&res.message);
            show_info_modal(
                conn,
                screen_num,
                win_id,
                text,
                scale,
                light,
                crate::i18n::tr("Repair Packages"),
                &msg_tr,
                &mut repaint,
            );
        }
        HitId::StartRamTest => {
            if state.ram_running {
                return;
            }
            state.ram_running = true;
            state.ram_prog_cur = 0;
            state.ram_prog_max = 5;
            state.ram_res = None;
            state.ram_cancel.store(false, Ordering::Relaxed);
            state.ram_test_text =
                crate::i18n::tr("Running live RAM pattern test (preserving OS headroom)…").into();
            let cancel = state.ram_cancel.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = storage_mem::run_quick_ram_test(
                    32,
                    |cur, tot| {
                        let _ = tx.send(WorkerMsg::RamProgress(cur, tot));
                        wake_pipe(wake_wr);
                    },
                    || cancel.load(Ordering::Relaxed),
                );
                let _ = tx.send(WorkerMsg::RamDone(res));
                wake_pipe(wake_wr);
            });
        }
        HitId::CancelRamTest => {
            state.ram_cancel.store(true, Ordering::Relaxed);
        }
        HitId::BootMemtest => {
            let res = storage_mem::trigger_boot_memtest(true);
            let msg_tr = crate::i18n::action_msg_tr(&res.message);
            show_info_modal(
                conn,
                screen_num,
                win_id,
                text,
                scale,
                light,
                crate::i18n::tr("Boot Memory Test"),
                &msg_tr,
                &mut repaint,
            );
        }
        HitId::RunDoctor => {
            launch_tab5(state, tx, wake_wr);
        }
        HitId::RestartShellSvc => {
            if state.action_inflight {
                return;
            }
            if let Some(why) = safety::gate(false) {
                let why_tr = crate::i18n::safety_tr(&why);
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    &why_tr,
                    &mut repaint,
                );
                return;
            }
            let target_prompt = state.data.shell.as_ref().and_then(|sh| {
                if let Some(u) = sh.failed_units.user.first() {
                    Some((u.clone(), crate::i18n::confirm_restart_unit(u, true)))
                } else {
                    sh.doctor
                        .stopped_residents
                        .first()
                        .map(|r| (r.clone(), crate::i18n::confirm_restart_unit(r, false)))
                }
            });
            let Some((target, prompt)) = target_prompt else {
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    crate::i18n::tr("No failed user systemd units or stopped shell services detected."),
                    &mut repaint,
                );
                return;
            };
            let ok = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win_id,
                text,
                scale,
                light,
                &ConfirmOpts {
                    title: crate::i18n::tr(DISPLAY_NAME),
                    heading: crate::i18n::tr("Restart Failed Shell Service"),
                    body: &prompt,
                    confirm_label: crate::i18n::tr("Restart"),
                    cancel_label: crate::i18n::tr("Cancel"),
                    danger: false,
                },
                &mut repaint,
            );
            if ok {
                state.action_inflight = true;
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let res = shell_report::restart_shell_service(&target);
                    let _ = tx.send(WorkerMsg::ActionDone("restart_shell".into(), res));
                    wake_pipe(wake_wr);
                });
            }
        }
        HitId::ToggleWatchdog => {
            if let Some(why) = safety::gate(false) {
                let why_tr = crate::i18n::safety_tr(&why);
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    &why_tr,
                    &mut repaint,
                );
                return;
            }
            let next = !state.watchdog_enabled();
            let res = watchdog::set_timer_enabled(next, state.watchdog_hours());
            if res.ok {
                state.cfg.insert("watchdog_enabled".into(), json!(next));
            } else {
                let msg_tr = crate::i18n::action_msg_tr(&res.message);
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    &msg_tr,
                    &mut repaint,
                );
            }
        }
        HitId::WatchdogCombo => {
            state.watchdog_combo_open = !state.watchdog_combo_open;
        }
        HitId::WatchdogChoice(idx) => {
            state.watchdog_combo_open = false;
            if let Some(&(mode_val, _)) = WATCHDOG_MODES.get(idx) {
                let mut ch = Map::new();
                ch.insert("watchdog_mode".into(), json!(mode_val));
                match settings::save(&ch) {
                    Ok(_) => {
                        state.cfg.insert("watchdog_mode".into(), json!(mode_val));
                    }
                    Err(e) => {
                        let e_tr = crate::i18n::action_msg_tr(&e);
                        show_info_modal(
                            conn,
                            screen_num,
                            win_id,
                            text,
                            scale,
                            light,
                            crate::i18n::tr(DISPLAY_NAME),
                            &e_tr,
                            &mut repaint,
                        );
                    }
                }
            }
        }
        HitId::EacGate(idx) => {
            if let Some(open) = state.eac_open.get_mut(idx) {
                *open = !*open;
            }
        }
        HitId::CopyEacFix => {
            let Some(cmd) = state.data.eac.as_ref().and_then(EacScan::fix_command) else {
                return;
            };
            let copied = if let Some(clip) = clipboard {
                clip.set_text(conn, win_id, cmd.to_string());
                true
            } else {
                false
            };
            let footer = state
                .data
                .eac
                .as_ref()
                .map(eac_copy_footer)
                .unwrap_or_default();
            let msg = crate::i18n::clipboard_eac_msg(copied, cmd, &footer);
            show_info_modal(
                conn,
                screen_num,
                win_id,
                text,
                scale,
                light,
                crate::i18n::tr(DISPLAY_NAME),
                &msg,
                &mut repaint,
            );
        }
        HitId::CopyReport => {
            if !state.data.has_any() {
                if state.scans_inflight == 0 {
                    launch_all_scans(state, tx, wake_wr);
                }
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    crate::i18n::tr("Diagnostics are scanning; please try again in a moment."),
                    &mut repaint,
                );
                return;
            }
            let report = shell_report::build_support_report(&state.data);
            if let Some(clip) = clipboard {
                clip.set_text(conn, win_id, report);
            }
            show_info_modal(
                conn,
                screen_num,
                win_id,
                text,
                scale,
                light,
                crate::i18n::tr(DISPLAY_NAME),
                crate::i18n::tr("Privacy-scrubbed Support Report copied to clipboard."),
                &mut repaint,
            );
        }
        HitId::SaveReport => {
            if !state.data.has_any() {
                if state.scans_inflight == 0 {
                    launch_all_scans(state, tx, wake_wr);
                }
                show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    crate::i18n::tr("Diagnostics are scanning; please try again in a moment."),
                    &mut repaint,
                );
                return;
            }
            let report = shell_report::build_support_report(&state.data);
            let Some(out_path) = pick_save_report_path() else {
                return;
            };
            match config::atomic_write_text(&out_path, &report) {
                Ok(()) => show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    &crate::i18n::saved_report_msg(true, &out_path.display().to_string()),
                    &mut repaint,
                ),
                Err(e) => show_info_modal(
                    conn,
                    screen_num,
                    win_id,
                    text,
                    scale,
                    light,
                    crate::i18n::tr(DISPLAY_NAME),
                    &crate::i18n::saved_report_msg(false, &e.to_string()),
                    &mut repaint,
                ),
            }
        }
        // Released-only controls (see the ButtonRelease handler).
        HitId::StressMode(_) | HitId::StressDur(_) | HitId::StressOpt(_) | HitId::StressStartStop
        | HitId::CheckupRun | HitId::CheckupMode(_) | HitId::CheckupOpen(_) => {}
        HitId::PageScrollbar => {
            let max_sc = (state.content_h - state.viewport_h).max(0);
            if max_sc > 0 && state.viewport_h > 0 {
                let frac = ((click_y - state.viewport_y0) as f32 / state.viewport_h as f32)
                    .clamp(0.0, 1.0);
                state.set_current_scroll((frac * max_sc as f32).round() as i32);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_idle_loop_blocks_forever_only_when_every_source_is_an_fd() {
        assert_eq!(idle_poll_timeout(false, true, true, 0), -1);
        assert_eq!(idle_poll_timeout(true, true, true, 0), 100);
        // Fallback poll: wakes at most once a second, never a 0 ms busy spin.
        assert_eq!(idle_poll_timeout(false, false, true, 0), CFG_POLL_MS as i32);
        assert_eq!(idle_poll_timeout(false, true, false, 400), 600);
        assert_eq!(idle_poll_timeout(false, false, false, 5_000), 1);
        assert_eq!(idle_poll_timeout(false, false, false, u64::MAX), 1);
    }

    #[test]
    fn test_config_watch_never_creates_folders_in_a_read_only_session() {
        let base = std::env::temp_dir().join(format!("nfua-sc-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("theme")).unwrap();
        let targets = [
            base.join("theme/theme.json"),
            base.join("missing/settings.json"),
            PathBuf::from("/"),
        ];
        // Gated: only the existing folder is watched, nothing is created, fallback stays on.
        let (w, complete) = split_watch_targets(&targets, |_| false);
        assert_eq!(w, vec![base.join("theme/theme.json")]);
        assert!(!complete);
        assert!(!base.join("missing").exists());
        // Writable: the missing folder is created private (0700) and watched.
        let (w, complete) = split_watch_targets(&targets[..2], |_| true);
        assert_eq!(w.len(), 2);
        assert!(complete);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(base.join("missing")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_modern_c6_palette_tokens() {
        let _g = crate::tests_env_lock();
        let old_cfg = env::var("XDG_CONFIG_HOME").ok();
        let old_home = env::var("HOME").ok();
        let fake_cfg = env::temp_dir().join(format!("nfua-c6-tok-{}", std::process::id()));
        env::set_var("XDG_CONFIG_HOME", &fake_cfg);
        env::set_var("HOME", &fake_cfg);

        let dark = Palette::from_mode(false, "#3898ff");
        assert_eq!(dark.tok.canvas, (0x06, 0x07, 0x09));
        assert_eq!(dark.tok.sidebar, (0x0c, 0x0e, 0x13));
        assert_eq!(dark.tok.card, (0x12, 0x15, 0x1c));
        assert_eq!(dark.tok.card2, (0x1b, 0x20, 0x2b));
        assert_eq!(dark.tok.border, (0x2c, 0x34, 0x45));
        assert_eq!(dark.tok.r_card, 12);
        assert_eq!(dark.tok.r_pill, 999);

        let light = Palette::from_mode(true, "#0078d7");
        assert_eq!(light.tok.canvas, (0xf5, 0xf6, 0xf9));
        assert_eq!(light.tok.sidebar, (0xef, 0xf1, 0xf6));
        assert_eq!(light.tok.card, (0xff, 0xff, 0xff));

        match old_cfg {
            Some(v) => env::set_var("XDG_CONFIG_HOME", v),
            None => env::remove_var("XDG_CONFIG_HOME"),
        }
        match old_home {
            Some(v) => env::set_var("HOME", v),
            None => env::remove_var("HOME"),
        }
    }

    #[test]
    fn test_esports_hero_card_renders_offscreen() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut surf = ShmSurface::new_offscreen(1400, 900);
        let pal = Palette::from_mode(false, "#3898ff");
        let rep = esports_grade::evaluate(&esports_grade::EsportsInputs {
            compositor_on: Some(false),
            wm_name: Some("nfua-wm".into()),
            primary_hz: Some(160.0),
            primary_max_hz: Some(160.0),
            mem_total_mb: Some(65536),
            mem_avail_mb: Some(48000),
            shell_rss_mb: Some(500.0),
            shell_proc_count: 20,
            active_timers: Some(10),
            governor: Some("performance".into()),
            clocksource: Some("tsc".into()),
            scroll_daemon_active: Some(true),
            scroll_factor: Some(3),
            pointer_devices: vec![("Mouse".into(), true, 0.0)],
            ..Default::default()
        });
        let mut hits = Vec::new();
        let h_wide = draw_esports_hero_card(
            &mut surf,
            &mut text,
            &pal,
            2.0,
            &mut hits,
            None,
            Some(&rep),
            20,
            20,
            1320,
            0,
            900,
        );
        assert!(h_wide > 120);
        assert!(hits.iter().any(|hz| hz.id == HitId::ScanEsports));
    }

    #[test]
    fn test_diagnostic_summary_and_filters() {
        let items = build_diagnostics(&FullReportData::default());
        assert_eq!(items.len(), 12);
        assert_eq!(items[EAC_ITEM].title, eac::TITLE);
        let sum = summarize_health(&items, 5, false);
        assert!(sum.scanning);
        assert_eq!(sum.total, 12);
        assert_eq!(sum.errors, 0);
        assert_eq!(sum.warnings, 0);
        assert!(filter_matches(CheckSeverity::Fail, FilterMode::Issues));
        assert!(!filter_matches(CheckSeverity::Pass, FilterMode::Issues));
        assert!(filter_matches(CheckSeverity::Warn, FilterMode::Warnings));
        assert!(filter_matches(CheckSeverity::Pass, FilterMode::Passed));
    }

    #[test]
    fn test_eac_diagnostic_severity_and_action() {
        let fake = eac::tests::FakeRoot::green();
        let mut data = FullReportData {
            eac: Some(eac::scan_root(&fake.0, false)),
            ..Default::default()
        };
        let item = &build_diagnostics(&data)[EAC_ITEM];
        assert_eq!(item.severity, CheckSeverity::Pass);
        assert_eq!(item.detail, "8/8 Ready");
        assert!(matches!(item.action, Some((HitId::ScanProcs, ..))));

        fake.cmdline("quiet");
        data.eac = Some(eac::scan_root(&fake.0, false));
        let item = &build_diagnostics(&data)[EAC_ITEM];
        assert_eq!(item.severity, CheckSeverity::Warn);
        assert!(item.detail.contains("Kernel Boot Parameters"));
        assert!(matches!(item.action, Some((HitId::CopyEacFix, ..))));
        let e = data.eac.as_ref().unwrap();
        assert!(eac_warning_text(e).is_none());
        assert!(eac_copy_footer(e).contains(eac::BOOT_PARAMS_UNDO_COMMAND));

        fake.write(
            "/proc/modules",
            b"nvidia 14823424 163 - Live 0x0000000000000000 (OE)\n",
        );
        data.eac = Some(eac::scan_root(&fake.0, false));
        let e = data.eac.as_ref().unwrap();
        let w = eac_warning_text(e).expect("red warning in the card");
        assert!(w.contains("nvidia") && w.contains(eac::BOOT_PARAMS_UNDO_COMMAND));
        assert!(eac_copy_footer(e).contains("WARNING"));
    }

    fn finding(pid: i32, key: &str) -> ProcFinding {
        ProcFinding {
            pid,
            name: key.to_string(),
            key: key.to_string(),
            idle_min: 30,
            cpu_pct: 0.0,
            wineprefix: None,
            reasons: Vec::new(),
        }
    }

    #[test]
    fn test_proc_selection_follows_the_process_across_rescans() {
        // Regression: the selection was kept by row index, so after a rescan that
        // reordered the list "Close Cleanly" pointed at a different process.
        let old = vec![finding(100, "alpha"), finding(200, "beta")];
        let reordered = vec![finding(300, "gamma"), finding(200, "beta"), finding(100, "alpha")];
        assert_eq!(reselect_proc_row(&old, Some(1), &reordered), Some(1));
        assert_eq!(reselect_proc_row(&old, Some(0), &reordered), Some(2));
        // The selected process is gone: no selection rather than its neighbour.
        let gone = vec![finding(100, "alpha")];
        assert_eq!(reselect_proc_row(&old, Some(1), &gone), None);
        // PID reused by another program: not the same row.
        let reused = vec![finding(200, "other")];
        assert_eq!(reselect_proc_row(&old, Some(1), &reused), None);
        assert_eq!(reselect_proc_row(&old, None, &reordered), None);
        assert_eq!(reselect_proc_row(&old, Some(9), &reordered), None);
    }

    #[test]
    fn test_keyboard_page_step_follows_the_viewport() {
        assert_eq!(page_step(px_i(600, 2.0), 2.0), px_i(552, 2.0));
        assert_eq!(page_step(px_i(1000, 1.0), 1.0), 952);
        // Tiny viewports still move.
        assert_eq!(page_step(0, 2.0), px_i(64, 2.0));
    }

    #[test]
    fn test_sidebar_fits_every_bold_nav_label() {
        // Regression: the selected (bold) "Storage, Memory & Packages" label was cut
        // at the status dot at 200 %.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        for scale in [1.0f32, 1.25, 1.5, 2.0, 3.0] {
            let sb_w = sidebar_width(&mut text, scale);
            assert!(sb_w >= px_i(SIDEBAR_MIN_W, scale));
            // Same geometry as the nav items in render_frame.
            let pad = px_i(12, scale);
            let text_x = pad + px_i(13, scale) + px_i(17, scale) + px_i(9, scale);
            let nav_w = sb_w - pad * 2;
            let clip_x = pad + nav_w - px_i(12, scale) - px_i(7, scale) - px_i(6, scale);
            for label in TABS {
                let w = text.layout_line(label, 12.0, scale, FontRole::UiBold).width_phys;
                assert!(
                    text_x + w <= clip_x,
                    "{label:?} clipped at scale {scale}: {} > {clip_x}",
                    text_x + w
                );
            }
        }
    }

    #[test]
    fn ukrainian_render_and_sidebar_fit_without_overlap() {
        const CHILD_ENV: &str = "NFUA_SYSCHECK_I18N_CHILD";
        if env::var_os(CHILD_ENV).as_deref() == Some(std::ffi::OsStr::new("1")) {
            let cfg_home = env::temp_dir().join(format!("nfua-syscheck-uk-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&cfg_home);
            std::fs::create_dir_all(cfg_home.join("nfua")).unwrap();
            env::set_var("XDG_CONFIG_HOME", &cfg_home);
            env::set_var("HOME", &cfg_home);

            let locale_path = nfua_common_rs::i18n::locale_file();
            let mut surf_en = ShmSurface::new_offscreen(1040, 660);
            let mut surf_uk = ShmSurface::new_offscreen(1040, 660);
            let mut icons = IconLoader::new();
            let Some(mut text) = TextEngine::new(None) else {
                let _ = std::fs::remove_dir_all(&cfg_home);
                return;
            };

            nfua_common_rs::i18n::save_locale_to(&locale_path, "en").unwrap();
            crate::i18n::reload();
            assert_eq!(crate::i18n::locale(), "en");
            let mut st_en = AppState::new(0);
            st_en.watchdog_combo_open = true;
            render_frame(&mut surf_en, &mut text, &mut icons, &mut st_en, 1.0);

            nfua_common_rs::i18n::save_locale_to(&locale_path, "uk").unwrap();
            crate::i18n::reload();
            assert_eq!(crate::i18n::locale(), "uk");
            assert_ne!(crate::i18n::tr(DISPLAY_NAME), DISPLAY_NAME);

            for scale in [1.0f32, 2.0] {
                let sb_w = sidebar_width(&mut text, scale);
                let pad = px_i(12, scale);
                let text_x = pad + px_i(13, scale) + px_i(17, scale) + px_i(9, scale);
                let nav_w = sb_w - pad * 2;
                let clip_x = pad + nav_w - px_i(12, scale) - px_i(7, scale) - px_i(6, scale);
                for label in TABS {
                    let tr_lbl = crate::i18n::tr(label);
                    let w = text.layout_line(tr_lbl, 12.0, scale, FontRole::UiBold).width_phys;
                    assert!(
                        text_x + w <= clip_x,
                        "uk nav label {tr_lbl:?} clipped at scale {scale}: {} > {clip_x}",
                        text_x + w
                    );
                }
            }

            let mut st_uk = AppState::new(0);
            render_frame(&mut surf_uk, &mut text, &mut icons, &mut st_uk, 1.0);
            assert_ne!(surf_en.pixels(), surf_uk.pixels());

            // Exercise every tab including Watchdog combo, Stress, Checkup, and filtered mode at 1x & narrow width.
            for tab in 0..TABS.len() {
                st_uk.set_tab(tab);
                if tab == 4 {
                    st_uk.watchdog_combo_open = true;
                }
                render_frame(&mut surf_uk, &mut text, &mut icons, &mut st_uk, 1.0);
                // Verify no horizontal overlap between hit zones on the same row.
                for i in 0..st_uk.hits.len() {
                    for j in (i + 1)..st_uk.hits.len() {
                        let a = st_uk.hits[i];
                        let b = st_uk.hits[j];
                        if matches!(a.id, HitId::WatchdogChoice(_)) || matches!(b.id, HitId::WatchdogChoice(_)) {
                            continue;
                        }
                        if matches!(a.id, HitId::WatchdogCombo) && matches!(b.id, HitId::ToggleWatchdog) {
                            continue;
                        }
                        let ox = a.rect.x.max(b.rect.x) < (a.rect.x + a.rect.w).min(b.rect.x + b.rect.w);
                        let oy = a.rect.y.max(b.rect.y) < (a.rect.y + a.rect.h).min(b.rect.y + b.rect.h);
                        assert!(!(ox && oy), "overlapping hits on tab {tab}: {:?} vs {:?}", a.id, b.id);
                    }
                }
            }

            let mut narrow = ShmSurface::new_offscreen(760, 520);
            for tab in [0usize, 4, STRESS_TAB, CHECKUP_TAB] {
                st_uk.set_tab(tab);
                render_frame(&mut narrow, &mut text, &mut icons, &mut st_uk, 1.0);
            }
            let _ = std::fs::remove_dir_all(&cfg_home);
            return;
        }

        let exe = env::current_exe().unwrap();
        let out = Command::new(exe)
            .args(["--exact", "ui::tests::ukrainian_render_and_sidebar_fit_without_overlap", "--nocapture"])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child test failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn main_tab_fix_buttons_fire_on_mouseup_and_cards_avoid_raw_jargon() {
        for h in [
            HitId::CloseProc,
            HitId::IgnoreProc,
            HitId::RestartAudio,
            HitId::FlushDns,
            HitId::RepairPackages,
            HitId::BootMemtest,
            HitId::RestartShellSvc,
            HitId::RunVramTest,
            HitId::StartRamTest,
            HitId::ToggleWatchdog,
        ] {
            assert!(is_main_mouseup_hit(h), "{h:?} must use mouseup");
        }
        assert!(!is_main_mouseup_hit(HitId::Tab(0)));
        assert!(!is_main_mouseup_hit(HitId::ProcRow(0)));

        let diags = build_diagnostics(&FullReportData::default());
        for d in &diags {
            assert!(!d.title.contains("EDAC") && !d.title.contains("MCE") && !d.title.contains("DSC"), "jargon in title: {}", d.title);
            assert!(!d.detail.contains("$NFUA_SYSROOT") && !d.detail.contains("EDAC") && !d.detail.contains("dpkg/apt"), "jargon in detail: {}", d.detail);
        }
    }
}
