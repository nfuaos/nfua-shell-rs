//! Shared EWMH `_NET_WM_ICON` publisher for NFUA OS Rust X11 windows.
//!
//! Resolves crisp multi-size (16px, 32px, 48px) PNG/SVG icons via [`crate::icon_loader::IconLoader`],
//! encodes them into the standard EWMH `_NET_WM_ICON` `[width, height, ARGB32...]` cardinal stream,
//! and automatically publishes `_NET_WM_PID` via [`crate::window_geom::set_wm_pid`] so Task Manager,
//! Taskbar, and Alt+Tab can always associate the window with its owning process and icon.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, PropMode, Window};
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icon_loader::{IconLoader, IconPixmap};

/// Standard icon sizes uploaded into `_NET_WM_ICON` (covers 100% and 200% HiDPI crispness).
const NET_WM_ICON_SIZES: &[u32] = &[16, 32, 48];

/// Encode one or more straight-RGBA8 [`IconPixmap`]s into an EWMH `_NET_WM_ICON` cardinal buffer
/// (`[width, height, ARGB32..., width2, height2, ARGB32...]`).
pub fn encode_net_wm_icon(pixmaps: &[&IconPixmap]) -> Vec<u32> {
    let cap: usize = pixmaps
        .iter()
        .map(|ic| 2 + (ic.w as usize).saturating_mul(ic.h as usize))
        .sum();
    let mut out = Vec::with_capacity(cap);
    for ic in pixmaps {
        let expected = (ic.w as usize).saturating_mul(ic.h as usize).saturating_mul(4);
        if ic.w == 0 || ic.h == 0 || ic.rgba.len() < expected {
            continue;
        }
        out.push(ic.w);
        out.push(ic.h);
        for px in ic.rgba[..expected].as_chunks::<4>().0 {
            let a = u32::from(px[3]);
            let r = u32::from(px[0]);
            let g = u32::from(px[1]);
            let b = u32::from(px[2]);
            out.push((a << 24) | (r << 16) | (g << 8) | b);
        }
    }
    out
}

/// Set `_NET_WM_PID` and `_NET_WM_ICON` on `win` using `icon_key` (e.g. `"nfua-taskmgr"`).
///
/// Always publishes `_NET_WM_PID` first via [`crate::window_geom::set_wm_pid`], then loads
/// multi-size icons via [`IconLoader`] and uploads `_NET_WM_ICON` if found. Returns `true`
/// when `_NET_WM_ICON` was written.
pub fn set_window_icon<C: Connection>(conn: &C, win: Window, icon_key: &str) -> bool {
    let mut loader = IconLoader::new();
    set_window_icon_with_loader(conn, win, icon_key, &mut loader)
}

/// Same as [`set_window_icon`], reusing an existing [`IconLoader`] cache.
pub fn set_window_icon_with_loader<C: Connection>(
    conn: &C,
    win: Window,
    icon_key: &str,
    loader: &mut IconLoader,
) -> bool {
    crate::window_geom::set_wm_pid(conn, win);

    let key = icon_key.trim();
    if key.is_empty() {
        return false;
    }

    let mut loaded: Vec<IconPixmap> = Vec::with_capacity(NET_WM_ICON_SIZES.len());
    for &sz in NET_WM_ICON_SIZES {
        if let Some(ic) = loader.load(key, sz) {
            loaded.push(ic.clone());
        }
    }
    if loaded.is_empty() {
        return false;
    }

    let refs: Vec<&IconPixmap> = loaded.iter().collect();
    let payload = encode_net_wm_icon(&refs);
    if payload.is_empty() {
        return false;
    }

    let Ok(cookie) = conn.intern_atom(false, b"_NET_WM_ICON") else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };

    conn.change_property32(
        PropMode::REPLACE,
        win,
        reply.atom,
        AtomEnum::CARDINAL,
        &payload,
    )
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_net_wm_icon_argb32_layout() {
        let ic1 = IconPixmap {
            w: 1,
            h: 1,
            rgba: vec![0x12, 0x34, 0x56, 0xfe],
        };
        let ic2 = IconPixmap {
            w: 2,
            h: 1,
            rgba: vec![0xff, 0x00, 0x00, 0xff, 0x00, 0x80, 0xff, 0x40],
        };
        let encoded = encode_net_wm_icon(&[&ic1, &ic2]);
        assert_eq!(
            encoded,
            vec![
                1,
                1,
                0xfe12_3456,
                2,
                1,
                0xffff_0000,
                0x4000_80ff,
            ]
        );
    }

    #[test]
    fn test_encode_net_wm_icon_skips_empty_or_truncated() {
        let bad = IconPixmap {
            w: 4,
            h: 4,
            rgba: vec![0u8; 8],
        };
        let zero = IconPixmap {
            w: 0,
            h: 0,
            rgba: vec![],
        };
        assert!(encode_net_wm_icon(&[&bad, &zero]).is_empty());
    }
}
