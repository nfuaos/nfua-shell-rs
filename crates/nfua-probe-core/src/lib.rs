//! OS-independent core of the NFUA Latency Probe, shared by the Linux and the Windows probe:
//!
//! * [`hist`] / [`stats`]: the polling telemetry engine (rate, tier, intervals, missing
//!   reports, stability, delivery, events per wakeup);
//! * [`bench`]: the standard `3 · 2 · 1 → 20 s → locked` benchmark of both windows;
//! * [`summary`]: the platform-neutral result of a run;
//! * [`card`]: the 1200×630 proof card, drawn through a platform [`card::Canvas`];
//! * [`validate`]: the opt-in online validation contract (schema v1);
//! * [`privacy`]: what never leaves the machine;
//! * [`accel`]: the OS pointer-acceleration state (shown, never submitted);
//! * [`keyboard`]: keyboard poll rate, Rapid Trigger taps and switch chatter from key stamps;
//! * [`frames`]: the frame-skip / missed-VBlank detector and its verdict badge;
//! * [`wheel`]: how far one wheel notch scrolls (the configured distance).
//!
//! No X11, no Linux system calls, no Win32: plain Rust and `serde_json`.

pub mod accel;
pub mod bench;
pub mod card;
pub mod demo;
pub mod frames;
pub mod hist;
pub mod http;
pub mod keyboard;
pub mod privacy;
pub mod stats;
pub mod strings;
pub mod summary;
pub mod validate;
pub mod wheel;
