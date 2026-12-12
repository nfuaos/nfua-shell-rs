//! Tab 2: Graphics, Display & Video diagnostics, 2-tier VRAM Health, and Live Display Link/DSC/Cable Telemetry.

use crate::sysroot;
use nfua_common_rs::shm_surface;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::CString;
use std::fs;
use std::path::Path;
use std::process::Command;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
use x11rb::rust_connection::RustConnection;

const I2C_SLAVE: libc::c_ulong = 0x0703;

const MESA_DRIVERS: &[&str] = &["amdgpu", "radeon", "i915", "xe", "nouveau"];
const NOT_USABLE: &[&str] = &[
    "simpledrm",
    "efidrm",
    "vesadrm",
    "virtio_gpu",
    "virtio-gpu",
    "vmwgfx",
    "qxl",
    "bochs-drm",
    "bochs",
    "cirrus",
    "cirrus-qemu",
    "hyperv_drm",
];
const REAL_GPU_DRIVERS: &[&str] = &["nvidia", "amdgpu", "radeon", "i915", "xe", "nouveau"];

pub fn is_asleep_power_state(rt: Option<&str>) -> bool {
    matches!(rt, Some("suspended" | "suspending" | "error"))
}

pub fn card_runtime_status(card_name: &str) -> Option<String> {
    if card_name.is_empty() {
        return None;
    }
    sysroot::read_text(&format!("/sys/class/drm/{card_name}/device/power/runtime_status"))
}

pub fn sleeping_state_label(rt_status: Option<&str>) -> Option<&'static str> {
    match rt_status {
        Some("suspended" | "suspending") => Some("asleep (power saving)"),
        Some("error") => Some("unavailable"),
        _ => None,
    }
}

fn gpu_power_state(card_name: &str) -> (Option<String>, &'static str) {
    let rt = card_runtime_status(card_name);
    let state = match rt.as_deref() {
        Some("suspended" | "suspending") => "powered down",
        Some("error") => "unavailable",
        _ => "",
    };
    (rt, state)
}

fn vendor_from_id(vid: &str) -> &'static str {
    match vid {
        "0x10de" => "nvidia",
        "0x1002" => "amd",
        "0x8086" => "intel",
        _ => "other",
    }
}

fn vendor_plain_name(vendor: &str) -> Option<&'static str> {
    match vendor {
        "nvidia" => Some("NVIDIA graphics"),
        "amd" => Some("AMD Radeon graphics"),
        "intel" => Some("Intel graphics"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct GpuCard {
    pub card: String,
    pub index: u32,
    pub path: String,
    pub vendor: String,
    pub vendor_id: Option<String>,
    pub device_id: Option<String>,
    pub driver: String,
    pub slot: Option<String>,
    pub pci: String,
    pub boot_vga: bool,
    pub name: String,
    pub render: Option<String>,
    pub render_node: Option<String>,
    pub usable: bool,
    pub real_gpu: bool,
    pub power: Option<String>,
    pub state: String,
}

/// Enumerate DRM cards in card-number order, strictly wake-free for sleeping cards.
pub fn drm_cards() -> Vec<GpuCard> {
    let mut out = Vec::new();
    for entry in sysroot::listdir("/sys/class/drm") {
        let Some(rest) = entry.strip_prefix("card") else {
            continue;
        };
        if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(index) = rest.parse::<u32>() else {
            continue;
        };
        let base = format!("/sys/class/drm/{entry}");
        let dev = format!("{base}/device");
        let (power, state) = gpu_power_state(&entry);

        let vid = sysroot::read_text(&format!("{dev}/vendor"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let dev_id = sysroot::read_text(&format!("{dev}/device"))
            .unwrap_or_default()
            .to_ascii_lowercase();

        let mut ue_driver = String::new();
        let mut slot = String::new();
        if let Some(ue) = sysroot::read_text(&format!("{dev}/uevent")) {
            for line in ue.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    match k.trim() {
                        "DRIVER" => ue_driver = v.trim().to_string(),
                        "PCI_SLOT_NAME" => slot = v.trim().to_ascii_lowercase(),
                        _ => {}
                    }
                }
            }
        }
        let drv_link = sysroot::readlink(&format!("{dev}/driver"));
        let driver = if !drv_link.is_empty() {
            Path::new(&drv_link)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string()
        } else {
            ue_driver
        };

        let vendor = vendor_from_id(&vid).to_string();
        let mut render = None;
        for dn in sysroot::listdir(&format!("{dev}/drm")) {
            if dn.starts_with("renderD") {
                render = Some(format!("/dev/dri/{dn}"));
                break;
            }
        }

        // Wake-free rule: NEVER read `product_name` when the card is asleep!
        let prod_name = if !state.is_empty() {
            None
        } else {
            sysroot::read_text(&format!("{dev}/product_name")).filter(|s| !s.is_empty())
        };
        let name = prod_name
            .or_else(|| vendor_plain_name(&vendor).map(str::to_string))
            .unwrap_or_else(|| {
                if !driver.is_empty() {
                    driver.clone()
                } else {
                    entry.clone()
                }
            });

        let boot_vga = sysroot::read_text(&format!("{dev}/boot_vga")).as_deref() == Some("1");
        let usable = !driver.is_empty() && !NOT_USABLE.contains(&driver.as_str());
        let real_gpu = usable
            && REAL_GPU_DRIVERS.contains(&driver.as_str())
            && vendor_plain_name(&vendor).is_some();

        out.push(GpuCard {
            card: entry,
            index,
            path: sysroot::path(&base).to_string_lossy().into_owned(),
            vendor,
            vendor_id: if vid.is_empty() { None } else { Some(vid) },
            device_id: if dev_id.is_empty() { None } else { Some(dev_id) },
            driver,
            slot: if slot.is_empty() { None } else { Some(slot.clone()) },
            pci: slot,
            boot_vga,
            name,
            render: render.clone(),
            render_node: render,
            usable,
            real_gpu,
            power,
            state: state.to_string(),
        });
    }
    out.sort_by_key(|c| c.index);
    out
}

pub fn nvidia_present(cards: &[GpuCard]) -> bool {
    if !sysroot::listdir("/proc/driver/nvidia/gpus").is_empty() {
        return true;
    }
    cards
        .iter()
        .any(|c| c.vendor_id.as_deref() == Some("0x10de") && c.driver == "nvidia")
}

pub fn driver_family(cards: &[GpuCard]) -> &'static str {
    let real: Vec<&GpuCard> = cards.iter().filter(|c| c.real_gpu).collect();
    if real.is_empty() {
        return "none";
    }
    let nv = real.iter().filter(|c| c.driver == "nvidia").count();
    if nv == 0 {
        "mesa"
    } else if nv < real.len() {
        "hybrid"
    } else {
        "nvidia"
    }
}

#[derive(Debug, Clone, Default)]
pub struct EdidSummary {
    pub monitor_name: String,
    pub edid_max_pclk_mhz: Option<f64>,
    pub edid_max_frl_rate: Option<u8>,
    #[allow(dead_code)]
    pub edid_dsc_capable: bool,
}

/// Parse base EDID + CEA-861 extension for monitor name, max pixel clock, and HDMI Forum VSDB max FRL.
pub fn parse_edid_summary(raw: &[u8]) -> EdidSummary {
    const HDR: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    if raw.len() < 128 || raw[..8] != HDR {
        return EdidSummary::default();
    }
    let mut name = String::new();
    let mut max_pclk_mhz = 0.0f64;
    let mut max_frl_rate = None;
    let mut edid_dsc = false;

    for off in [54usize, 72, 90, 108] {
        if off + 18 > raw.len() {
            continue;
        }
        let blk = &raw[off..off + 18];
        let pclk_10khz = (blk[0] as u16) | ((blk[1] as u16) << 8);
        if pclk_10khz > 0 {
            max_pclk_mhz = max_pclk_mhz.max(pclk_10khz as f64 / 100.0);
        } else if blk[3] == 0xFC {
            let slice = &blk[5..18];
            let end = slice.iter().position(|&b| b == b'\n').unwrap_or(slice.len());
            name = String::from_utf8_lossy(&slice[..end]).trim().to_string();
        } else if blk[3] == 0xFD && blk[9] != 0 && blk[9] != 0xFF {
            max_pclk_mhz = max_pclk_mhz.max(blk[9] as f64 * 10.0);
        }
    }

    let ext_count = raw[126] as usize;
    let max_blocks = raw.len() / 128;
    for idx in 1..=(ext_count.min(max_blocks.saturating_sub(1))) {
        let ext = &raw[idx * 128..(idx + 1) * 128];
        if ext.len() < 128 || ext[0] != 0x02 {
            continue;
        }
        let dtd_start = (ext[2] as usize).min(127);
        let mut pos = 4usize;
        while pos < dtd_start && pos < 127 {
            let hdr = ext[pos];
            let tag = (hdr >> 5) & 0x07;
            let ln = (hdr & 0x1F) as usize;
            let p_end = (pos + 1 + ln).min(128);
            let payload = &ext[pos + 1..p_end];
            pos += 1 + ln;
            if tag == 3 && payload.len() >= 7 && payload[..3] == [0xd8, 0x5d, 0xc4] {
                let max_tmds_mhz = payload[4] as f64 * 5.0;
                if max_tmds_mhz > 0.0 {
                    max_pclk_mhz = max_pclk_mhz.max(max_tmds_mhz);
                }
                max_frl_rate = Some((payload[6] >> 4) & 0x0F);
                if payload.len() >= 10 {
                    edid_dsc = (payload[9] & 0x80) != 0;
                }
            }
        }
        let mut dpos = dtd_start.max(4);
        while dpos + 18 <= 127 {
            let blk = &ext[dpos..dpos + 18];
            dpos += 18;
            let pclk_10khz = (blk[0] as u16) | ((blk[1] as u16) << 8);
            if pclk_10khz == 0 {
                break;
            }
            max_pclk_mhz = max_pclk_mhz.max(pclk_10khz as f64 / 100.0);
        }
    }

    EdidSummary {
        monitor_name: name,
        edid_max_pclk_mhz: if max_pclk_mhz > 0.0 {
            Some((max_pclk_mhz * 100.0).round() / 100.0)
        } else {
            None
        },
        edid_max_frl_rate: max_frl_rate,
        edid_dsc_capable: edid_dsc,
    }
}

fn dp_link_rate_info(bw: u8) -> (String, f64) {
    match bw {
        0x06 => ("RBR (1.62 Gbps/lane)".into(), 1.62 * 0.8),
        0x0a => ("HBR (2.70 Gbps/lane)".into(), 2.70 * 0.8),
        0x14 => ("HBR2 (5.40 Gbps/lane)".into(), 5.40 * 0.8),
        0x1e => ("HBR3 (8.10 Gbps/lane)".into(), 8.10 * 0.8),
        0x01 => ("UHBR10 (10.0 Gbps/lane, DP 2.1)".into(), 10.0 * 0.967),
        0x04 => ("UHBR13.5 (13.5 Gbps/lane, DP 2.1)".into(), 13.5 * 0.967),
        0x02 => ("UHBR20 (20.0 Gbps/lane, DP 2.1)".into(), 20.0 * 0.967),
        other => (
            format!("DP rate 0x{other:02x}"),
            (other as f64 * 0.27 * 0.8).max(1.0),
        ),
    }
}

fn hdmi_frl_info(frl: u8) -> (String, f64) {
    match frl {
        0 => ("TMDS (Legacy HDMI <=2.0)".into(), 14.4),
        1 => ("FRL 3x3 (9 Gbps)".into(), 9.0 * 0.88),
        2 => ("FRL 6x3 (18 Gbps)".into(), 18.0 * 0.88),
        3 => ("FRL 6x4 (24 Gbps)".into(), 24.0 * 0.88),
        4 => ("FRL 8x4 (32 Gbps)".into(), 32.0 * 0.88),
        5 => ("FRL 10x4 (40 Gbps)".into(), 40.0 * 0.88),
        6 => ("FRL 12x4 (48 Gbps)".into(), 48.0 * 0.88),
        7 => ("FRL-2 64+ Gbps".into(), 64.0 * 0.88),
        8 => ("FRL-2 80+ Gbps".into(), 80.0 * 0.88),
        9 => ("FRL-2 96 Gbps".into(), 96.0 * 0.88),
        other => (format!("HDMI FRL {other}"), 18.0),
    }
}

struct ScdcInfo {
    frl_rate: u8,
    ced_errors: u32,
}

fn read_scdc_i2c(i2c_dev: &str) -> Option<ScdcInfo> {
    if sysroot::is_mocked() || !Path::new(i2c_dev).exists() {
        return None;
    }
    let cpath = CString::new(i2c_dev).ok()?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
    if fd < 0 {
        return None;
    }
    let res = (|| {
        if unsafe { libc::ioctl(fd, I2C_SLAVE, 0x54 as libc::c_ulong) } < 0 {
            return None;
        }
        let read_reg = |reg: u8, out: &mut [u8]| -> bool {
            let w = unsafe { libc::write(fd, (&reg as *const u8).cast(), 1) };
            if w != 1 {
                return false;
            }
            let r = unsafe { libc::read(fd, out.as_mut_ptr().cast(), out.len()) };
            r == out.len() as isize
        };
        let mut ver = [0u8; 1];
        let mut frl_b = [0u8; 1];
        let mut st_b = [0u8; 1];
        if !read_reg(0x01, &mut ver) || !read_reg(0x31, &mut frl_b) || !read_reg(0x40, &mut st_b) {
            return None;
        }
        let mut ced = [0u8; 7];
        let mut ced_total = 0u32;
        if read_reg(0x50, &mut ced) {
            for i in (0..6).step_by(2) {
                let val = (ced[i] as u32) | (((ced[i + 1] & 0x7F) as u32) << 8);
                ced_total += val;
            }
        }
        Some(ScdcInfo {
            frl_rate: frl_b[0] & 0x0F,
            ced_errors: ced_total,
        })
    })();
    unsafe {
        libc::close(fd);
    }
    res
}

struct DpcdInfo {
    link_label: String,
    lanes: u8,
    capacity_gbps: f64,
    dsc_enabled: bool,
    symbol_errors: u32,
}

pub fn parse_dpcd_bytes(raw: &[u8]) -> Option<(String, u8, f64, bool, u32)> {
    if raw.len() < 0x102 {
        return None;
    }
    let bw = raw[0x100];
    let lanes = raw[0x101] & 0x1F;
    let dsc_en = raw.len() > 0x160 && (raw[0x160] & 0x01) != 0;
    let mut err_sum = 0u32;
    if raw.len() >= 0x216 {
        for i in (0x210..0x216).step_by(2) {
            let cnt = (raw[i] as u32) | (((raw[i + 1] & 0x7F) as u32) << 8);
            err_sum += cnt;
        }
    }
    let (label, eff_gbps) = dp_link_rate_info(bw);
    let cap_gbps = if lanes > 0 {
        ((eff_gbps * lanes as f64) * 100.0).round() / 100.0
    } else {
        0.0
    };
    Some((label, lanes, cap_gbps, dsc_en, err_sum))
}

#[derive(Debug, Clone, Serialize)]
pub struct DisplayInfo {
    pub name: String,
    pub primary: bool,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub refresh: Option<f64>,
    /// Highest refresh rate the output offers at its current resolution.
    pub max_refresh: Option<f64>,
}

/// Refresh rates on one `xrandr` mode line (`   3840x2160  60.00*+ 160.00  144.00`):
/// `(active rate, highest rate)`.
pub fn mode_line_rates(line: &str) -> (Option<f64>, Option<f64>) {
    let mut active = None;
    let mut max: Option<f64> = None;
    for tok in line.split_whitespace().skip(1) {
        let clean: String = tok
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        if let Ok(r) = clean.parse::<f64>() {
            if tok.contains('*') {
                active = Some(r);
            }
            max = Some(max.map_or(r, |m: f64| m.max(r)));
        }
    }
    (active, max)
}

fn parse_xrandr_text(text: &str) -> Vec<DisplayInfo> {
    let mut out: Vec<DisplayInfo> = Vec::new();
    for line in text.lines() {
        if !line.starts_with(' ') && !line.starts_with('\t') {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 && parts[1] == "connected" {
                let name = parts[0].to_string();
                let mut primary = false;
                let mut width = 0u32;
                let mut height = 0u32;
                let mut x = 0i32;
                let mut y = 0i32;
                for &tok in &parts[2..] {
                    if tok == "primary" {
                        primary = true;
                    } else if let Some((wh, xy)) = tok.split_once('+') {
                        if let Some((w_s, h_s)) = wh.split_once('x') {
                            if let (Ok(w), Ok(h)) = (w_s.parse::<u32>(), h_s.parse::<u32>()) {
                                width = w;
                                height = h;
                                if let Some((x_s, y_s)) = xy.split_once('+') {
                                    x = x_s.parse::<i32>().unwrap_or(0);
                                    y = y_s.parse::<i32>().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                out.push(DisplayInfo {
                    name,
                    primary,
                    width,
                    height,
                    x,
                    y,
                    refresh: None,
                    max_refresh: None,
                });
            }
        } else if let Some(cur) = out.last_mut() {
            let (active, max) = mode_line_rates(line);
            if active.is_some() {
                cur.refresh = active;
                cur.max_refresh = max;
            }
        }
    }
    out
}

/// Query connected RandR displays natively via `x11rb` (or `$NFUA_HW_XRANDR` mock file).
fn query_displays() -> BTreeMap<String, DisplayInfo> {
    let mut map = BTreeMap::new();
    if let Ok(fake) = env::var("NFUA_HW_XRANDR") {
        if !fake.is_empty() {
            if let Ok(txt) = fs::read_to_string(&fake) {
                for d in parse_xrandr_text(&txt) {
                    map.insert(d.name.clone(), d);
                }
                return map;
            }
        }
    }
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return map;
    }
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return map;
    };
    let root = conn.setup().roots[screen_num].root;
    let Some(res) = conn
        .randr_get_screen_resources_current(root)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return map;
    };
    let primary_out = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .unwrap_or(0);

    let mode_info: BTreeMap<u32, (f64, u16, u16)> = res
        .modes
        .iter()
        .filter_map(|m| {
            let htot = m.htotal as f64;
            let vtot = m.vtotal as f64;
            if htot > 0.0 && vtot > 0.0 && m.dot_clock > 0 {
                let hz = (m.dot_clock as f64) / (htot * vtot);
                Some((m.id, ((hz * 100.0).round() / 100.0, m.width, m.height)))
            } else {
                None
            }
        })
        .collect();
    let mode_rates: BTreeMap<u32, f64> = mode_info.iter().map(|(k, v)| (*k, v.0)).collect();

    for out_id in res.outputs {
        let Some(oi) = conn
            .randr_get_output_info(out_id, res.config_timestamp)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            continue;
        };
        if oi.connection != randr::Connection::CONNECTED {
            continue;
        }
        let name = String::from_utf8_lossy(&oi.name).into_owned();
        let (mut width, mut height, mut x, mut y, mut refresh) = (0u32, 0u32, 0i32, 0i32, None);
        let mut max_refresh: Option<f64> = None;
        if oi.crtc != 0 {
            if let Some(ci) = conn
                .randr_get_crtc_info(oi.crtc, res.config_timestamp)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                width = ci.width as u32;
                height = ci.height as u32;
                x = ci.x as i32;
                y = ci.y as i32;
                refresh = mode_rates.get(&ci.mode).copied();
                // Fastest mode this output offers at the same resolution.
                for mid in &oi.modes {
                    if let Some(&(hz, mw, mh)) = mode_info.get(mid) {
                        if u32::from(mw) == width && u32::from(mh) == height {
                            max_refresh = Some(max_refresh.map_or(hz, |m: f64| m.max(hz)));
                        }
                    }
                }
            }
        }
        map.insert(
            name.clone(),
            DisplayInfo {
                name,
                primary: out_id == primary_out,
                width,
                height,
                x,
                y,
                refresh,
                max_refresh,
            },
        );
    }
    map
}

#[derive(Debug, Clone, Serialize)]
pub struct ConnectorLink {
    pub connector: String,
    pub enabled: bool,
    pub monitor: String,
    pub mode: String,
    pub bpc: u32,
    pub required_gbps: Option<f64>,
    pub link: String,
    pub capacity_gbps: Option<f64>,
    pub dsc_active: Option<bool>,
    pub dsc_state: String,
    pub ced_errors: Option<u32>,
    pub cable_health: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DisplayLinksResult {
    pub connectors: Vec<ConnectorLink>,
    pub any_dsc: bool,
    pub any_cable_errors: bool,
    pub displays: BTreeMap<String, DisplayInfo>,
}

fn connector_link_info(
    conn_name: &str,
    displays_by_name: &BTreeMap<String, DisplayInfo>,
) -> Option<ConnectorLink> {
    let base = format!("/sys/class/drm/{conn_name}");
    let card_name = conn_name
        .split_once('-')
        .map(|(c, _)| c)
        .filter(|c| c.starts_with("card"))
        .unwrap_or("");
    let rt_status = if !card_name.is_empty() {
        card_runtime_status(card_name)
    } else {
        sysroot::read_text(&format!("{base}/device/power/runtime_status"))
    };
    if is_asleep_power_state(rt_status.as_deref()) {
        return None;
    }

    let status = sysroot::read_text(&format!("{base}/status")).unwrap_or_else(|| "unknown".into());
    let enabled =
        sysroot::read_text(&format!("{base}/enabled")).unwrap_or_else(|| "disabled".into());
    if status != "connected" {
        return None;
    }

    let edid_raw = sysroot::read_bytes(&format!("{base}/edid")).unwrap_or_default();
    let edid_info = parse_edid_summary(&edid_raw);
    let short = conn_name
        .split_once('-')
        .map(|(_, s)| s)
        .unwrap_or(conn_name)
        .to_string();
    let disp = displays_by_name
        .get(&short)
        .or_else(|| displays_by_name.get(&short.replace("HDMI-A-", "HDMI-")));

    let w = disp.map(|d| d.width).filter(|&v| v > 0);
    let h = disp.map(|d| d.height).filter(|&v| v > 0);
    let hz = disp.and_then(|d| d.refresh);

    let mut bpc = 8u32;
    let max_bpc_txt = sysroot::read_text(&format!("{base}/max bpc"))
        .or_else(|| sysroot::read_text(&format!("{base}/max_bpc")));
    if let Some(t) = max_bpc_txt {
        if let Ok(v) = t.parse::<u32>() {
            bpc = v.clamp(6, 12);
        }
    }

    let req_gbps = match (w, h, hz) {
        (Some(ww), Some(hh), Some(rr)) => {
            let val = (ww as f64 * hh as f64 * rr * 1.07 * 3.0 * bpc as f64) / 1e9;
            Some((val * 100.0).round() / 100.0)
        }
        _ => None,
    };

    let upper = conn_name.to_ascii_uppercase();
    let is_hdmi = upper.contains("HDMI");
    let is_dp = upper.contains("DP") && !is_hdmi;
    let mut link_label = "Active link".to_string();
    let mut cap_gbps: Option<f64> = None;
    let mut ced_errors: Option<u32> = None;
    let mut dsc_active: Option<bool> = None;
    let mut cable_health = "OK".to_string();

    if let Some(mock_scdc) = sysroot::read_text(&format!("{base}/scdc_status")) {
        let mut kv = BTreeMap::new();
        for part in mock_scdc.split_whitespace() {
            if let Some((k, v)) = part.split_once('=') {
                kv.insert(k, v);
            }
        }
        let frl = kv
            .get("frl_rate")
            .and_then(|s| s.parse::<u8>().ok())
            .unwrap_or(0);
        ced_errors = Some(
            kv.get("ced")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0),
        );
        let (flabel, fcap) = hdmi_frl_info(frl);
        link_label = flabel;
        cap_gbps = Some((fcap * 100.0).round() / 100.0);
        if let Some(&d) = kv.get("dsc") {
            dsc_active = Some(matches!(d, "1" | "true" | "yes"));
        }
    } else if is_hdmi {
        let ddc_link = sysroot::readlink(&format!("{base}/ddc"));
        if !ddc_link.is_empty() {
            if let Some(i2c_name) = Path::new(&ddc_link).file_name().and_then(|s| s.to_str()) {
                if let Some(scdc) = read_scdc_i2c(&format!("/dev/{i2c_name}")) {
                    let (flabel, fcap) = hdmi_frl_info(scdc.frl_rate);
                    link_label = flabel;
                    cap_gbps = Some((fcap * 100.0).round() / 100.0);
                    ced_errors = Some(scdc.ced_errors);
                }
            }
        }
        if cap_gbps.is_none() {
            if let Some(frl) = edid_info.edid_max_frl_rate {
                if frl > 0 {
                    let (flabel, fcap) = hdmi_frl_info(frl);
                    link_label = format!("{flabel} (EDID max)");
                    cap_gbps = Some((fcap * 100.0).round() / 100.0);
                }
            }
        }
    } else if is_dp {
        if let Some(dpcd_raw) = sysroot::read_bytes(&format!("{base}/dpcd")) {
            if let Some((lbl, lanes, cap, dsc_en, errs)) = parse_dpcd_bytes(&dpcd_raw) {
                let d = DpcdInfo {
                    link_label: lbl,
                    lanes,
                    capacity_gbps: cap,
                    dsc_enabled: dsc_en,
                    symbol_errors: errs,
                };
                link_label = format!("{} × {} lanes", d.link_label, d.lanes);
                cap_gbps = Some(d.capacity_gbps);
                dsc_active = Some(d.dsc_enabled);
                ced_errors = Some(d.symbol_errors);
            }
        }
    }

    if dsc_active.is_none() {
        if let Some(req) = req_gbps {
            if let Some(cap) = cap_gbps.filter(|&c| c > 0.0) {
                dsc_active = Some(req > cap);
            } else if let (Some(max_pclk), Some(ww), Some(hh), Some(rr)) =
                (edid_info.edid_max_pclk_mhz, w, h, hz)
            {
                let active_pclk_mhz = (ww as f64 * hh as f64 * rr * 1.07) / 1e6;
                if active_pclk_mhz > max_pclk * 1.02 {
                    dsc_active = Some(true);
                }
            }
        }
    }

    if let Some(errs) = ced_errors {
        if errs > 0 {
            cable_health = format!("Warning: {errs} link errors detected");
        }
    }

    let dsc_state = match dsc_active {
        Some(true) => "DSC Active",
        Some(false) => "Uncompressed",
        None => "Unknown",
    }
    .to_string();

    let monitor = if !edid_info.monitor_name.is_empty() {
        edid_info.monitor_name
    } else if let Some(d) = disp {
        d.name.clone()
    } else {
        short.clone()
    };

    let mode = match (w, h, hz) {
        (Some(ww), Some(hh), Some(rr)) => format!("{ww}x{hh} @ {rr:.2} Hz"),
        _ => "Unknown".into(),
    };

    Some(ConnectorLink {
        connector: short,
        enabled: enabled == "enabled" || (w.is_some() && h.is_some()),
        monitor,
        mode,
        bpc,
        required_gbps: req_gbps,
        link: link_label,
        capacity_gbps: cap_gbps,
        dsc_active,
        dsc_state,
        ced_errors,
        cable_health,
    })
}

pub fn display_links() -> DisplayLinksResult {
    let by_name = query_displays();
    let mut connectors = Vec::new();
    for entry in sysroot::listdir("/sys/class/drm") {
        if let Some((left, right)) = entry.split_once('-') {
            if let Some(num) = left.strip_prefix("card") {
                if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) && !right.is_empty() {
                    if let Some(info) = connector_link_info(&entry, &by_name) {
                        connectors.push(info);
                    }
                }
            }
        }
    }
    connectors.sort_by(|a, b| (!a.enabled).cmp(&(!b.enabled)).then_with(|| a.connector.cmp(&b.connector)));
    let any_dsc = connectors.iter().any(|c| c.dsc_active == Some(true));
    let any_cable_errors = connectors.iter().any(|c| c.ced_errors.unwrap_or(0) > 0);
    DisplayLinksResult {
        connectors,
        any_dsc,
        any_cable_errors,
        displays: by_name,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VramCardFinding {
    pub card: String,
    pub name: String,
    pub driver: String,
    pub vram_total_mb: Option<u64>,
    pub vram_used_mb: Option<u64>,
    pub ras_ce: Option<u64>,
    pub ras_ue: Option<u64>,
    pub state: String,
    pub power: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VramHealth {
    pub cards: Vec<VramCardFinding>,
    pub errors: Vec<String>,
    pub ok: bool,
}

fn which_exists(bin: &str) -> bool {
    let path_env = env::var("PATH").unwrap_or_default();
    for dir in path_env.split(':') {
        if dir.is_empty() {
            continue;
        }
        let cand = Path::new(dir).join(bin);
        if cand.is_file() {
            return true;
        }
    }
    false
}

pub fn scan_vram_health() -> VramHealth {
    let cards = drm_cards();
    let mut findings = Vec::new();
    let mut errors = Vec::new();

    for c in &cards {
        let rt_status = c
            .power
            .clone()
            .or_else(|| card_runtime_status(&c.card));
        if let Some(asleep_label) = sleeping_state_label(rt_status.as_deref()) {
            findings.push(VramCardFinding {
                card: c.card.clone(),
                name: c.name.clone(),
                driver: c.driver.clone(),
                vram_total_mb: None,
                vram_used_mb: None,
                ras_ce: None,
                ras_ue: None,
                state: asleep_label.to_string(),
                power: rt_status,
            });
            continue;
        }
        let dev_base = format!("/sys/class/drm/{}/device", c.card);
        let vram_total_mb = sysroot::read_text(&format!("{dev_base}/mem_info_vram_total"))
            .and_then(|s| s.parse::<u64>().ok())
            .map(|b| b / (1024 * 1024));
        let vram_used_mb = sysroot::read_text(&format!("{dev_base}/mem_info_vram_used"))
            .and_then(|s| s.parse::<u64>().ok())
            .map(|b| b / (1024 * 1024));
        let ras_ue = sysroot::read_text(&format!("{dev_base}/ras/ue_count"))
            .and_then(|s| s.parse::<u64>().ok());
        let ras_ce = sysroot::read_text(&format!("{dev_base}/ras/ce_count"))
            .and_then(|s| s.parse::<u64>().ok());

        if let Some(ue) = ras_ue {
            if ue > 0 {
                errors.push(format!("{}: {ue} uncorrectable RAS VRAM error(s)", c.name));
            }
        }

        findings.push(VramCardFinding {
            card: c.card.clone(),
            name: c.name.clone(),
            driver: c.driver.clone(),
            vram_total_mb,
            vram_used_mb,
            ras_ce,
            ras_ue,
            state: if c.state.is_empty() {
                "awake".into()
            } else {
                c.state.clone()
            },
            power: rt_status,
        });
    }

    let nv_awake = cards
        .iter()
        .any(|c| c.driver == "nvidia" && !is_asleep_power_state(c.power.as_deref()));
    if !sysroot::is_mocked() && nv_awake && nvidia_present(&cards) && which_exists("nvidia-smi") {
        if let Ok(out) = Command::new("nvidia-smi")
            .args([
                "--query-gpu=name,memory.total,memory.used,remapped_rows.uncorrectable,ecc.errors.uncorrected.volatile.total",
                "--format=csv,noheader,nounits",
            ])
            .output()
        {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                for line in stdout.lines() {
                    let parts: Vec<&str> = line.split(',').map(str::trim).collect();
                    if parts.len() >= 4 {
                        if let Ok(remapped) = parts[3].parse::<u64>() {
                            if remapped > 0 {
                                errors.push(format!(
                                    "{}: {remapped} uncorrectable remapped VRAM rows",
                                    parts[0]
                                ));
                            }
                        }
                    }
                    if parts.len() >= 3 {
                        if let Some(first) = findings.first_mut() {
                            if first.vram_total_mb.is_none() {
                                if let Ok(tot) = parts[1].parse::<u64>() {
                                    first.vram_total_mb = Some(tot);
                                    if let Ok(usd) = parts[2].parse::<u64>() {
                                        first.vram_used_mb = Some(usd);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let klog_text = sysroot::read_text("/var/log/kern_errors.log").or_else(|| {
        if !sysroot::is_mocked() && which_exists("journalctl") {
            Command::new("journalctl")
                .args(["-k", "-b", "-n", "120", "--no-pager", "-o", "cat"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        } else {
            None
        }
    });

    if let Some(kt) = klog_text {
        for line in kt.lines() {
            let low = line.to_ascii_lowercase();
            let hit = low.contains("nvrm: xid")
                || (low.contains("amdgpu") && (low.contains("gpu reset") || low.contains("ras")))
                || ((low.contains("i915") || low.contains("xe "))
                    && (low.contains("gpu hang") || low.contains("resetting")));
            if hit {
                let s: String = line.trim().chars().take(160).collect();
                errors.push(s);
            }
        }
    }

    errors.truncate(10);
    let ok = errors.is_empty();
    VramHealth {
        cards: findings,
        errors,
        ok,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct QuickVramTestResult {
    pub ran: bool,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renderer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tested_mb: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mismatches: Option<u32>,
    pub skipped_reason: String,
}

/// Tier 2 on-demand safe Quick GPU VRAM pattern check.
///
/// Honors offscreen/software-renderer skips honestly and never reports PASSED unless an actual
/// hardware OpenGL/VBO write-and-readback verification completes.
pub fn run_quick_vram_test(chunk_mb: u32) -> QuickVramTestResult {
    if env::var("QT_QPA_PLATFORM").ok().as_deref() == Some("offscreen") {
        return QuickVramTestResult {
            ran: false,
            ok: true,
            renderer: None,
            tested_mb: None,
            mismatches: None,
            skipped_reason: "Skipped on offscreen platform (no hardware VRAM context).".into(),
        };
    }
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return QuickVramTestResult {
            ran: false,
            ok: true,
            renderer: None,
            tested_mb: None,
            mismatches: None,
            skipped_reason: "No active X11 display for OpenGL VRAM context.".into(),
        };
    }

    // Attempt real GLX offscreen pbuffer + VBO write/readback via dlopen("libGL.so.1") + libX11.so.6.
    // On Xvfb / llvmpipe or without GLX/readback, returns honest skipped_reason cleanly.
    run_glx_vram_probe(chunk_mb)
}

fn run_glx_vram_probe(chunk_mb: u32) -> QuickVramTestResult {
    unsafe {
        let libx11 = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY);
        let libgl = libc::dlopen(c"libGL.so.1".as_ptr(), libc::RTLD_LAZY);
        if libx11.is_null() || libgl.is_null() {
            if !libx11.is_null() {
                libc::dlclose(libx11);
            }
            if !libgl.is_null() {
                libc::dlclose(libgl);
            }
            return QuickVramTestResult {
                ran: false,
                ok: true,
                renderer: None,
                tested_mb: None,
                mismatches: None,
                skipped_reason: "Skipped (unverified: OpenGL/GLX libraries unavailable).".into(),
            };
        }

        let out = (|| -> QuickVramTestResult {
            type XOpenDisplayFn = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
            type XCloseDisplayFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
            type XDefaultScreenFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
            type GlXChooseFBConfigFn = unsafe extern "C" fn(
                *mut libc::c_void,
                libc::c_int,
                *const libc::c_int,
                *mut libc::c_int,
            ) -> *mut *mut libc::c_void;
            type GlXCreatePbufferFn = unsafe extern "C" fn(
                *mut libc::c_void,
                *mut libc::c_void,
                *const libc::c_int,
            ) -> libc::c_ulong;
            type GlXDestroyPbufferFn = unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong);
            type GlXCreateNewContextFn = unsafe extern "C" fn(
                *mut libc::c_void,
                *mut libc::c_void,
                libc::c_int,
                *mut libc::c_void,
                libc::c_int,
            ) -> *mut libc::c_void;
            type GlXDestroyContextFn = unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void);
            type GlXMakeContextCurrentFn = unsafe extern "C" fn(
                *mut libc::c_void,
                libc::c_ulong,
                libc::c_ulong,
                *mut libc::c_void,
            ) -> libc::c_int;
            type GlXGetProcAddressFn = unsafe extern "C" fn(*const u8) -> *mut libc::c_void;
            type XFreeFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;

            macro_rules! load_sym {
                ($lib:expr, $name:literal, $ty:ty) => {{
                    let p = libc::dlsym($lib, $name.as_ptr());
                    if p.is_null() {
                        return QuickVramTestResult {
                            ran: false,
                            ok: true,
                            renderer: None,
                            tested_mb: None,
                            mismatches: None,
                            skipped_reason:
                                "Skipped (unverified: GLX symbols unavailable in active runtime)."
                                    .into(),
                        };
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(p)
                }};
            }

            let x_open: XOpenDisplayFn = load_sym!(libx11, c"XOpenDisplay", XOpenDisplayFn);
            let x_close: XCloseDisplayFn = load_sym!(libx11, c"XCloseDisplay", XCloseDisplayFn);
            let x_screen: XDefaultScreenFn = load_sym!(libx11, c"XDefaultScreen", XDefaultScreenFn);
            let x_free: XFreeFn = load_sym!(libx11, c"XFree", XFreeFn);
            let glx_choose: GlXChooseFBConfigFn =
                load_sym!(libgl, c"glXChooseFBConfig", GlXChooseFBConfigFn);
            let glx_pbuf: GlXCreatePbufferFn =
                load_sym!(libgl, c"glXCreatePbuffer", GlXCreatePbufferFn);
            let glx_destroy_pbuf: GlXDestroyPbufferFn =
                load_sym!(libgl, c"glXDestroyPbuffer", GlXDestroyPbufferFn);
            let glx_ctx: GlXCreateNewContextFn =
                load_sym!(libgl, c"glXCreateNewContext", GlXCreateNewContextFn);
            let glx_destroy_ctx: GlXDestroyContextFn =
                load_sym!(libgl, c"glXDestroyContext", GlXDestroyContextFn);
            let glx_make: GlXMakeContextCurrentFn =
                load_sym!(libgl, c"glXMakeContextCurrent", GlXMakeContextCurrentFn);
            let glx_gpa: GlXGetProcAddressFn =
                load_sym!(libgl, c"glXGetProcAddressARB", GlXGetProcAddressFn);

            let dpy = x_open(std::ptr::null());
            if dpy.is_null() {
                return QuickVramTestResult {
                    ran: false,
                    ok: true,
                    renderer: None,
                    tested_mb: None,
                    mismatches: None,
                    skipped_reason: "Skipped: could not open X11 display for GLX context.".into(),
                };
            }
            let scr = x_screen(dpy);
            // GLX_DRAWABLE_TYPE = 0x8010, GLX_PBUFFER_BIT = 0x0004, GLX_RENDER_TYPE = 0x8011, GLX_RGBA_BIT = 0x0001
            let fb_attrs: [libc::c_int; 5] = [0x8010, 0x0004, 0x8011, 0x0001, 0];
            let mut nfb: libc::c_int = 0;
            let fbs = glx_choose(dpy, scr, fb_attrs.as_ptr(), &mut nfb);
            if fbs.is_null() || nfb <= 0 {
                x_close(dpy);
                return QuickVramTestResult {
                    ran: false,
                    ok: true,
                    renderer: None,
                    tested_mb: None,
                    mismatches: None,
                    skipped_reason: "Skipped: no GLX Pbuffer FBConfig available.".into(),
                };
            }
            let fb = *fbs;
            x_free(fbs.cast());

            // GLX_PBUFFER_WIDTH = 0x8041, GLX_PBUFFER_HEIGHT = 0x8040
            let pb_attrs: [libc::c_int; 5] = [0x8041, 16, 0x8040, 16, 0];
            let pbuf = glx_pbuf(dpy, fb, pb_attrs.as_ptr());
            if pbuf == 0 {
                x_close(dpy);
                return QuickVramTestResult {
                    ran: false,
                    ok: true,
                    renderer: None,
                    tested_mb: None,
                    mismatches: None,
                    skipped_reason: "Skipped: offscreen OpenGL pbuffer unavailable.".into(),
                };
            }
            // GLX_RGBA_TYPE = 0x8014
            let ctx = glx_ctx(dpy, fb, 0x8014, std::ptr::null_mut(), 1);
            if ctx.is_null() || glx_make(dpy, pbuf, pbuf, ctx) == 0 {
                if !ctx.is_null() {
                    glx_destroy_ctx(dpy, ctx);
                }
                glx_destroy_pbuf(dpy, pbuf);
                x_close(dpy);
                return QuickVramTestResult {
                    ran: false,
                    ok: true,
                    renderer: None,
                    tested_mb: None,
                    mismatches: None,
                    skipped_reason: "Skipped: OpenGL context unavailable.".into(),
                };
            }

            let gl_get_str_p = libc::dlsym(libgl, c"glGetString".as_ptr());
            let gl_finish_p = libc::dlsym(libgl, c"glFinish".as_ptr());
            let renderer = if !gl_get_str_p.is_null() {
                let gl_get_str: unsafe extern "C" fn(u32) -> *const libc::c_char =
                    std::mem::transmute(gl_get_str_p);
                let ptr = gl_get_str(0x1F01); // GL_RENDERER
                if !ptr.is_null() {
                    std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
                } else {
                    String::new()
                }
            } else {
                String::new()
            };

            let low = renderer.to_ascii_lowercase();
            let result = if ["llvmpipe", "softpipe", "swrast", "swiftshader", "lavapipe"]
                .iter()
                .any(|tok| low.contains(tok))
            {
                QuickVramTestResult {
                    ran: false,
                    ok: true,
                    renderer: Some(renderer.clone()),
                    tested_mb: None,
                    mismatches: None,
                    skipped_reason: format!(
                        "Software renderer ({renderer}) active — skipped physical VRAM pattern check."
                    ),
                }
            } else {
                let gen_buf_p = glx_gpa(c"glGenBuffers".as_ptr().cast());
                let del_buf_p = glx_gpa(c"glDeleteBuffers".as_ptr().cast());
                let bind_buf_p = glx_gpa(c"glBindBuffer".as_ptr().cast());
                let buf_data_p = glx_gpa(c"glBufferData".as_ptr().cast());
                let get_sub_p = glx_gpa(c"glGetBufferSubData".as_ptr().cast());
                if gen_buf_p.is_null()
                    || del_buf_p.is_null()
                    || bind_buf_p.is_null()
                    || buf_data_p.is_null()
                    || get_sub_p.is_null()
                    || gl_finish_p.is_null()
                {
                    QuickVramTestResult {
                        ran: false,
                        ok: true,
                        renderer: Some(renderer),
                        tested_mb: None,
                        mismatches: None,
                        skipped_reason: "Skipped (unverified: OpenGL buffer readback API unavailable in active context).".into(),
                    }
                } else {
                    let gl_gen: unsafe extern "C" fn(i32, *mut u32) =
                        std::mem::transmute(gen_buf_p);
                    let gl_del: unsafe extern "C" fn(i32, *const u32) =
                        std::mem::transmute(del_buf_p);
                    let gl_bind: unsafe extern "C" fn(u32, u32) =
                        std::mem::transmute(bind_buf_p);
                    let gl_data: unsafe extern "C" fn(u32, isize, *const u8, u32) =
                        std::mem::transmute(buf_data_p);
                    let gl_get: unsafe extern "C" fn(u32, isize, isize, *mut u8) =
                        std::mem::transmute(get_sub_p);
                    let gl_finish: unsafe extern "C" fn() = std::mem::transmute(gl_finish_p);

                    let tile_bytes = 2usize * 1024 * 1024;
                    let tiles = (chunk_mb / 2).clamp(1, 8);
                    let pats: [[u8; 4]; 4] = [
                        [0xAA, 0x55, 0xAA, 0x55],
                        [0x55, 0xAA, 0x55, 0xAA],
                        [0xFF, 0xFF, 0xFF, 0xFF],
                        [0x00, 0x00, 0x00, 0x00],
                    ];
                    let mut mismatches = 0u32;
                    let mut verified = 0u32;
                    let mut pat_buf = vec![0u8; tile_bytes];
                    let mut readback = vec![0u8; tile_bytes];
                    for idx in 0..tiles {
                        let p4 = pats[(idx as usize) % pats.len()];
                        for chunk in pat_buf.as_chunks_mut::<4>().0 {
                            chunk.copy_from_slice(&p4);
                        }
                        let mut vbo = 0u32;
                        gl_gen(1, &mut vbo);
                        if vbo == 0 {
                            break;
                        }
                        // GL_ARRAY_BUFFER = 0x8892, GL_STATIC_DRAW = 0x88E4
                        gl_bind(0x8892, vbo);
                        gl_data(0x8892, tile_bytes as isize, pat_buf.as_ptr(), 0x88E4);
                        gl_finish();
                        gl_get(0x8892, 0, tile_bytes as isize, readback.as_mut_ptr());
                        gl_bind(0x8892, 0);
                        gl_del(1, &vbo);
                        verified += 1;
                        if readback != pat_buf {
                            mismatches += 1;
                        }
                    }
                    if verified == 0 {
                        QuickVramTestResult {
                            ran: false,
                            ok: true,
                            renderer: Some(renderer),
                            tested_mb: None,
                            mismatches: None,
                            skipped_reason:
                                "Skipped (unverified: could not allocate test GPU buffer).".into(),
                        }
                    } else {
                        QuickVramTestResult {
                            ran: true,
                            ok: mismatches == 0,
                            renderer: Some(renderer),
                            tested_mb: Some(verified * 2),
                            mismatches: Some(mismatches),
                            skipped_reason: String::new(),
                        }
                    }
                }
            };

            glx_make(dpy, 0, 0, std::ptr::null_mut());
            glx_destroy_ctx(dpy, ctx);
            glx_destroy_pbuf(dpy, pbuf);
            x_close(dpy);
            result
        })();

        libc::dlclose(libgl);
        libc::dlclose(libx11);
        out
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct GpuDisplayScan {
    pub cards: Vec<GpuCard>,
    pub driver_family: String,
    pub hybrid_dual_gpu: bool,
    pub render_nodes: Vec<String>,
    pub vaapi_ready: bool,
    pub nvdec_ready: bool,
    pub av1_status: String,
    pub vulkan_icds: Vec<String>,
    pub has_32bit_libs: bool,
    pub controller_udev_rules: bool,
    pub compositor_on: Option<bool>,
    pub shell_scale: f32,
    pub vram: VramHealth,
    pub display_links: DisplayLinksResult,
    pub issues: Vec<String>,
    pub usable_count: usize,
}

pub fn scan(include_display_links: bool) -> GpuDisplayScan {
    let cards = drm_cards();
    let real_count = cards.iter().filter(|c| c.real_gpu).count();
    let usable_count = cards.iter().filter(|c| c.usable).count();
    let drv_fam = driver_family(&cards).to_string();

    let render_nodes: Vec<String> = sysroot::listdir("/dev/dri")
        .into_iter()
        .filter(|n| n.starts_with("renderD"))
        .map(|n| sysroot::path(&format!("/dev/dri/{n}")).to_string_lossy().into_owned())
        .collect();
    let vaapi_ready = !render_nodes.is_empty()
        && cards
            .iter()
            .any(|c| matches!(c.driver.as_str(), "amdgpu" | "radeon" | "i915" | "xe"));
    let nvdec_ready = nvidia_present(&cards);
    let mut av1_status = "Check via vainfo/NVDEC".to_string();
    if !sysroot::is_mocked() && which_exists("vainfo") {
        if let Ok(out) = Command::new("vainfo").output() {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if text.contains("VAProfileAV1") {
                av1_status = "AV1 hardware decode supported (VA-API)".into();
            } else if out.status.success() {
                av1_status = "VA-API active (no AV1 profile reported)".into();
            }
        }
    }

    let mut icd_set = BTreeSet::new();
    for dir in ["/usr/share/vulkan/icd.d", "/etc/vulkan/icd.d"] {
        for f in sysroot::listdir(dir) {
            if f.ends_with(".json") {
                icd_set.insert(f);
            }
        }
    }
    let vulkan_icds: Vec<String> = icd_set.into_iter().collect();

    let has_32bit_libs =
        sysroot::is_dir("/lib/i386-linux-gnu") || sysroot::is_dir("/usr/lib/i386-linux-gnu");
    let mut udev_files = sysroot::listdir("/lib/udev/rules.d");
    udev_files.extend(sysroot::listdir("/etc/udev/rules.d"));
    let controller_udev_rules = udev_files.iter().any(|f| {
        let low = f.to_ascii_lowercase();
        low.contains("game") || low.contains("steam") || low.contains("joystick")
    });

    let mut compositor_on = None;
    if !sysroot::is_mocked() && which_exists("xfconf-query") {
        if let Ok(out) = Command::new("xfconf-query")
            .args(["-c", "xfwm4", "-p", "/general/use_compositing"])
            .output()
        {
            if out.status.success() {
                compositor_on = Some(
                    String::from_utf8_lossy(&out.stdout)
                        .trim()
                        .eq_ignore_ascii_case("true"),
                );
            }
        }
    }

    let shell_scale = shm_surface::detect_scale_strict(None, 0);
    let vram = scan_vram_health();
    let links = if include_display_links {
        display_links()
    } else {
        DisplayLinksResult {
            connectors: Vec::new(),
            any_dsc: false,
            any_cable_errors: false,
            displays: BTreeMap::new(),
        }
    };

    let mut issues = Vec::new();
    if real_count == 0 {
        issues.push("No hardware GPU driver detected (llvmpipe/software fallback risk)".into());
    }
    if vulkan_icds.is_empty() {
        issues.push("No Vulkan ICD JSON files found in /usr/share/vulkan/icd.d".into());
    }
    if !vram.ok {
        issues.extend(vram.errors.clone());
    }
    if links.any_cable_errors {
        issues.push(
            "Display link / HDMI CED or DP symbol errors detected (try a shorter certified cable)"
                .into(),
        );
    }

    let _ = MESA_DRIVERS;
    GpuDisplayScan {
        cards,
        driver_family: drv_fam,
        hybrid_dual_gpu: real_count >= 2,
        render_nodes,
        vaapi_ready,
        nvdec_ready,
        av1_status,
        vulkan_icds,
        has_32bit_libs,
        controller_udev_rules,
        compositor_on,
        shell_scale,
        vram,
        display_links: links,
        issues,
        usable_count,
    }
}
