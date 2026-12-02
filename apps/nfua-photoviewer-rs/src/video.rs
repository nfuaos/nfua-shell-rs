//! Embedded `mpv --wid` video player controller for `nfua-photoviewer-rs`.
//!
//! - Creates a child X11 window strictly fitted inside the canvas viewport (above the video bar)
//!   and resizes/hides it automatically on window resize, panel toggle, fullscreen, or modal open.
//! - Spawns `mpv` (overridable via `NFUA_PHOTOVIEWER_MPV` in tests) with `--wid=<child_xid>`,
//!   `--no-osc`, `--no-osd-bar`, `--keep-open=yes`, `--loop-file=inf`, `--hwdec=auto-safe`,
//!   `--no-input-default-bindings`, `--input-vo-keyboard=no`, `--input-cursor=no`,
//!   and a private `--input-ipc-server=<runtime>/nfua-photoviewer-mpv-<pid>-<seq>.sock`.
//! - Guaranteed RAII `Drop` cleanup: always kills & reaps the `mpv` child PID (`child.kill()` +
//!   `child.wait()`) and removes the IPC socket — zero orphan `mpv` processes ever possible!

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, Gravity, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::ui::Rect;

static MPV_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy)]
pub struct VideoHudState {
    pub paused: bool,
    pub muted: bool,
    pub volume: i32,
    pub pos_secs: f64,
    pub duration_secs: f64,
}

pub struct MpvPlayer {
    child: Child,
    child_win: Window,
    ipc_sock: PathBuf,
    path: PathBuf,
    viewport: Rect,
    visible: bool,
    pub paused: bool,
    pub muted: bool,
    pub volume: i32,
    pub pos_secs: f64,
    pub duration_secs: f64,
    last_poll: Instant,
}

impl MpvPlayer {
    pub fn spawn(
        conn: &RustConnection,
        screen_num: usize,
        parent_win: Window,
        viewport: Rect,
        path: &Path,
        volume: i32,
        muted: bool,
    ) -> Result<Self, String> {
        let screen = &conn.setup().roots[screen_num];
        let depth = screen.root_depth;
        let child_win = conn.generate_id().map_err(|e| format!("xid: {e}"))?;
        let w = viewport.w.max(2) as u16;
        let h = viewport.h.max(2) as u16;
        let aux = CreateWindowAux::new()
            .background_pixel(screen.black_pixel)
            .bit_gravity(Gravity::NORTH_WEST)
            .event_mask(EventMask::NO_EVENT);
        conn.create_window(
            depth,
            child_win,
            parent_win,
            viewport.x as i16,
            viewport.y as i16,
            w,
            h,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &aux,
        )
        .map_err(|e| format!("create video child window: {e}"))?;
        let _ = conn.map_window(child_win);
        let _ = conn.sync();

        let runtime_dir = paths::xdg_base(XdgKind::Runtime);
        let _ = fs::create_dir_all(&runtime_dir);
        let seq = MPV_SEQ.fetch_add(1, Ordering::Relaxed);
        let ipc_sock = runtime_dir.join(format!(
            "nfua-photoviewer-mpv-{}-{seq}.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&ipc_sock);

        let mpv_bin = env::var("NFUA_PHOTOVIEWER_MPV")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "mpv".to_string());
        let vol = volume.clamp(0, 100);

        let wid_arg = format!("--wid={child_win}");
        let vol_arg = format!("--volume={vol}");
        let mute_arg = if muted { "--mute=yes" } else { "--mute=no" };
        let ipc_arg = format!("--input-ipc-server={}", ipc_sock.display());

        let child = match Command::new(&mpv_bin)
            .args([
                wid_arg.as_str(),
                "--no-osc",
                "--no-osd-bar",
                "--osd-level=0",
                "--keep-open=yes",
                "--loop-file=inf",
                "--hwdec=auto-safe",
                "--really-quiet",
                "--no-terminal",
                "--no-input-default-bindings",
                "--input-vo-keyboard=no",
                "--input-cursor=no",
                "--input-cursor-passthrough=yes",
                vol_arg.as_str(),
                mute_arg,
                ipc_arg.as_str(),
                "--",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                let _ = conn.destroy_window(child_win);
                let _ = conn.flush();
                let _ = fs::remove_file(&ipc_sock);
                return Err(format!("spawn {mpv_bin}: {e}"));
            }
        };

        Ok(Self {
            child,
            child_win,
            ipc_sock,
            path: path.to_path_buf(),
            viewport,
            visible: true,
            paused: false,
            muted,
            volume: vol,
            pos_secs: 0.0,
            duration_secs: 0.0,
            last_poll: Instant::now() - Duration::from_secs(1),
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn wid(&self) -> Window {
        self.child_win
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_alive(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_none()
    }

    pub fn hud_state(&self) -> VideoHudState {
        VideoHudState {
            paused: self.paused,
            muted: self.muted,
            volume: self.volume,
            pos_secs: self.pos_secs,
            duration_secs: self.duration_secs,
        }
    }

    pub fn set_viewport(&mut self, conn: &RustConnection, rect: Rect) {
        if self.viewport == rect {
            return;
        }
        self.viewport = rect;
        let _ = conn.configure_window(
            self.child_win,
            &ConfigureWindowAux::new()
                .x(rect.x)
                .y(rect.y)
                .width(rect.w.max(2) as u32)
                .height(rect.h.max(2) as u32),
        );
        let _ = conn.flush();
    }

    pub fn set_visible(&mut self, conn: &RustConnection, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if visible {
            let _ = conn.map_window(self.child_win);
        } else {
            let _ = conn.unmap_window(self.child_win);
        }
        let _ = conn.flush();
    }

    fn send_ipc(&self, json_cmd: &str) -> bool {
        let Ok(mut s) = UnixStream::connect(&self.ipc_sock) else {
            return false;
        };
        let _ = s.set_write_timeout(Some(Duration::from_millis(25)));
        let _ = s.set_read_timeout(Some(Duration::from_millis(25)));
        writeln!(s, "{json_cmd}").is_ok()
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        let cmd = format!(r#"{{"command":["set_property","pause",{paused}]}}"#);
        let _ = self.send_ipc(&cmd);
    }

    pub fn toggle_pause(&mut self) {
        let next = !self.paused;
        self.set_paused(next);
    }

    pub fn set_mute(&mut self, muted: bool) {
        self.muted = muted;
        let cmd = format!(r#"{{"command":["set_property","mute",{muted}]}}"#);
        let _ = self.send_ipc(&cmd);
    }

    pub fn toggle_mute(&mut self) {
        let next = !self.muted;
        self.set_mute(next);
    }

    pub fn set_volume(&mut self, vol: i32) {
        self.volume = vol.clamp(0, 100);
        if self.volume > 0 && self.muted {
            self.muted = false;
            let _ = self.send_ipc(r#"{"command":["set_property","mute",false]}"#);
        }
        let cmd = format!(r#"{{"command":["set_property","volume",{}]}}"#, self.volume);
        let _ = self.send_ipc(&cmd);
    }

    pub fn adjust_volume(&mut self, delta: i32) {
        self.set_volume(self.volume + delta);
    }

    pub fn seek_absolute(&mut self, secs: f64) {
        let clamped = if self.duration_secs > 0.0 {
            secs.clamp(0.0, self.duration_secs)
        } else {
            secs.max(0.0)
        };
        self.pos_secs = clamped;
        let cmd = format!(r#"{{"command":["seek",{clamped:.3},"absolute"]}}"#);
        let _ = self.send_ipc(&cmd);
    }

    /// Poll `time-pos`, `duration`, and `pause` over mpv's JSON IPC (rate-limited to 250 ms,
    /// short timeout so the X11 event loop NEVER stalls). Returns `true` if HUD state changed.
    pub fn poll_ipc_state(&mut self) -> bool {
        let now = Instant::now();
        if now.duration_since(self.last_poll) < Duration::from_millis(250) {
            return false;
        }
        self.last_poll = now;
        let Ok(mut stream) = UnixStream::connect(&self.ipc_sock) else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(15)));
        let _ = stream.set_read_timeout(Some(Duration::from_millis(15)));
        let batch = concat!(
            r#"{"command":["get_property","time-pos"],"request_id":1}"#,
            "\n",
            r#"{"command":["get_property","duration"],"request_id":2}"#,
            "\n",
            r#"{"command":["get_property","pause"],"request_id":3}"#,
            "\n",
        );
        if stream.write_all(batch.as_bytes()).is_err() {
            return false;
        }
        let mut reader = BufReader::new(stream);
        let mut changed = false;
        let mut seen = 0u8;
        for _ in 0..8 {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&line) {
                        let rid = v.get("request_id").and_then(Value::as_u64);
                        let data = v.get("data");
                        match (rid, data) {
                            (Some(1), Some(d)) => {
                                if let Some(pos) = d.as_f64() {
                                    if (pos - self.pos_secs).abs() >= 0.2 {
                                        self.pos_secs = pos.max(0.0);
                                        changed = true;
                                    }
                                }
                                seen |= 1;
                            }
                            (Some(2), Some(d)) => {
                                if let Some(dur) = d.as_f64() {
                                    if dur > 0.0 && (dur - self.duration_secs).abs() >= 0.2 {
                                        self.duration_secs = dur;
                                        changed = true;
                                    }
                                }
                                seen |= 2;
                            }
                            (Some(3), Some(d)) => {
                                if let Some(p) = d.as_bool() {
                                    if p != self.paused {
                                        self.paused = p;
                                        changed = true;
                                    }
                                }
                                seen |= 4;
                            }
                            _ => {}
                        }
                        if seen == 7 {
                            break;
                        }
                    }
                }
            }
        }
        changed
    }

    pub fn stop_and_destroy(self, conn: &RustConnection) {
        let win = self.child_win;
        drop(self); // Runs Drop: sends quit, kills & waits PID, removes IPC sock!
        let _ = conn.unmap_window(win);
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        let _ = self.send_ipc(r#"{"command":["quit"]}"#);
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.ipc_sock);
    }
}
