//! Which display stack the probe's frames go through: a native X server with no compositor
//! (direct scan-out, the NFUA OS default), a native X server with a compositor, or XWayland
//! under a Wayland compositor.
//!
//! The X server the probe is connected to is the truth: the `XWAYLAND` extension, or RandR
//! outputs named `XWAYLAND…` (older XWayland without the extension), mark XWayland. Only when the
//! server says nothing either way (no extension, no RandR outputs) do `WAYLAND_DISPLAY` /
//! `XDG_SESSION_TYPE=wayland` decide, so a hidden Xvfb started from a Wayland terminal still reads
//! as the native X server it is.

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::ConnectionExt as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayStack {
    /// Native X11, nobody owns `_NET_WM_CM_Sn`: windows go straight to the screen.
    X11Direct,
    /// Native X11 with a compositor owning `_NET_WM_CM_Sn`.
    X11Composited,
    /// XWayland: every frame goes through the Wayland compositor.
    XWayland,
}

/// What the X server itself says it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerKind {
    XWayland,
    Native,
    /// No `XWAYLAND` extension and no RandR outputs to tell by.
    Unknown,
}

impl DisplayStack {
    /// English label; translate with [`crate::strings::tr`].
    pub fn label(self) -> &'static str {
        match self {
            DisplayStack::X11Direct => "X11 · Uncomposited Direct",
            DisplayStack::X11Composited => "X11 · Composited",
            DisplayStack::XWayland => "Wayland / XWayland · Composited",
        }
    }

    /// Stable id for JSON.
    pub fn key(self) -> &'static str {
        match self {
            DisplayStack::X11Direct => "x11-direct",
            DisplayStack::X11Composited => "x11-composited",
            DisplayStack::XWayland => "xwayland",
        }
    }
}

/// `WAYLAND_DISPLAY` set or `XDG_SESSION_TYPE=wayland`.
pub fn env_says_wayland(get: &dyn Fn(&str) -> Option<String>) -> bool {
    get("WAYLAND_DISPLAY").is_some_and(|v| !v.trim().is_empty())
        || get("XDG_SESSION_TYPE").is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"))
}

/// The server's own answer, from the `XWAYLAND` extension and the RandR output names.
pub fn server_kind(has_xwayland_ext: bool, output_names: &[String]) -> ServerKind {
    if has_xwayland_ext || output_names.iter().any(|n| n.to_ascii_uppercase().starts_with("XWAYLAND")) {
        ServerKind::XWayland
    } else if output_names.is_empty() {
        ServerKind::Unknown
    } else {
        ServerKind::Native
    }
}

pub fn classify(server: ServerKind, env_wayland: bool, compositor: bool) -> DisplayStack {
    match server {
        ServerKind::XWayland => DisplayStack::XWayland,
        ServerKind::Unknown if env_wayland => DisplayStack::XWayland,
        _ if compositor => DisplayStack::X11Composited,
        _ => DisplayStack::X11Direct,
    }
}

fn output_names<C: Connection>(conn: &C, screen: usize) -> Vec<String> {
    let root = conn.setup().roots[screen].root;
    let Some(res) = conn.randr_get_screen_resources_current(root).ok().and_then(|c| c.reply().ok()) else {
        return Vec::new();
    };
    res.outputs
        .iter()
        .filter_map(|&o| conn.randr_get_output_info(o, res.config_timestamp).ok()?.reply().ok())
        .map(|i| String::from_utf8_lossy(&i.name).into_owned())
        .collect()
}

/// Detect the stack of the server behind `conn` (a few round trips; call on demand).
pub fn detect<C: Connection>(conn: &C, screen: usize) -> DisplayStack {
    let ext = conn.query_extension(b"XWAYLAND").ok().and_then(|c| c.reply().ok()).is_some_and(|r| r.present);
    let server = server_kind(ext, &output_names(conn, screen));
    let env = |k: &str| std::env::var(k).ok();
    classify(server, env_says_wayland(&env), nfua_common_rs::x11::compositor_running(conn, screen))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_decides_before_the_environment() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(server_kind(true, &[]), ServerKind::XWayland);
        assert_eq!(server_kind(false, &names(&["XWAYLAND0"])), ServerKind::XWayland);
        assert_eq!(server_kind(false, &names(&["HDMI-0", "DP-2"])), ServerKind::Native);
        assert_eq!(server_kind(false, &[]), ServerKind::Unknown);
        // XWayland is composited whatever owns the selection.
        assert_eq!(classify(ServerKind::XWayland, false, false), DisplayStack::XWayland);
        // A native server (an Xvfb started from a Wayland terminal) ignores the environment.
        assert_eq!(classify(ServerKind::Native, true, false), DisplayStack::X11Direct);
        assert_eq!(classify(ServerKind::Native, true, true), DisplayStack::X11Composited);
        // Only a server that says nothing lets the environment decide.
        assert_eq!(classify(ServerKind::Unknown, true, false), DisplayStack::XWayland);
        assert_eq!(classify(ServerKind::Unknown, false, true), DisplayStack::X11Composited);
        assert_eq!(classify(ServerKind::Unknown, false, false), DisplayStack::X11Direct);
    }

    #[test]
    fn the_wayland_environment_is_read_strictly() {
        let env = |pairs: &'static [(&'static str, &'static str)]| move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string());
        assert!(env_says_wayland(&env(&[("WAYLAND_DISPLAY", "wayland-0")])));
        assert!(env_says_wayland(&env(&[("XDG_SESSION_TYPE", "Wayland")])));
        assert!(!env_says_wayland(&env(&[("WAYLAND_DISPLAY", " ")])));
        assert!(!env_says_wayland(&env(&[("XDG_SESSION_TYPE", "x11")])));
        assert!(!env_says_wayland(&env(&[])));
        assert_eq!(DisplayStack::X11Direct.key(), "x11-direct");
    }
}
