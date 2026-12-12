//! Capture protocol shared by the Vulkan layer (`libnfua_hud.so`, inside the game) and the
//! capture daemon (`nfua-capture-d`). Depends on `libc` only, so the layer stays small.
//!
//! - [`ctl`]: the shared control page (one sealed memfd of atomics, mapped by both sides) with
//!   the slot hand-off state machine, the CFR capture grid and the Alt+Z menu state.
//! - [`msg`]: the few messages sent over the socket, little-endian, versioned.
//! - [`sock`]: abstract `SOCK_SEQPACKET` socket, peer credential check, fd passing.
//! - [`game`]: game name for clip folders, fixed at capture start.

pub mod config;
pub mod ctl;
pub mod game;
pub mod menu;
pub mod msg;
pub mod sock;

/// Protocol version carried in `HELLO` and in the control page.
pub const PROTO_VERSION: u32 = 1;
