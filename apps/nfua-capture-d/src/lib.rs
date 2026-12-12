//! NFUA capture daemon library: the GPU side (Vulkan Video encode, colour conversion, ring
//! import), stream helpers, the replay/record/screenshot writers, the Alt+Z bar and the
//! fail-safe input grab (evdev, or X11 without a readable keyboard).

pub mod audio;
pub mod cli;
pub mod input;
pub mod selftest;
pub mod save;
pub mod server;
pub mod shot;
pub mod stream;
pub mod vk;
pub mod worker;
pub mod xinput;
