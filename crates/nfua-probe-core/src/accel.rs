//! The OS pointer-acceleration state of the measured mouse: what the cursor does with the raw
//! counts the probe times. Read-only and local: it is shown in the window and on the proof card,
//! never submitted (the v1 payload has no field for it).
//!
//! * Linux / X11: the libinput driver's `libinput Accel Profile Enabled` (`adaptive`, `flat`) and
//!   `libinput Accel Speed` properties of the pointer, see [`MouseAccelState::from_libinput`].
//! * Windows: `SPI_GETMOUSE` (Enhance Pointer Precision is `params[2]`) and `SPI_GETMOUSESPEED`
//!   (1 … 20, 10 = the 6/11 notch, the only 1:1 one), see [`MouseAccelState::from_windows`].

use crate::summary::Tone;

/// Pointer acceleration as the OS applies it. `detail` is English; [`MouseAccelState::text`]
/// gives it in the user's language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MouseAccelState {
    /// No acceleration and no scaling: one count is one pixel.
    Flat { detail: String },
    /// Acceleration is on (libinput adaptive, Windows Enhance Pointer Precision).
    AccelOn { detail: String },
    /// No acceleration, but the speed scales every count by a constant.
    Scaled { detail: String },
    /// Not readable here (Wayland compositor, no libinput driver, …).
    Unknown { detail: String },
}

/// `|speed|` below this is libinput's `0.00`.
const SPEED_EPS: f32 = 0.005;

/// `SPI_GETMOUSESPEED` of the 6/11 notch: the only 1:1 setting.
pub const WIN_SPEED_1TO1: u32 = 10;

/// English → Ukrainian for the parts of a detail, longest first.
const UK: &[(&str, &str)] = &[
    ("Adaptive Accel ON", "Адаптивна увімк."),
    ("Custom Accel ON", "Власна крива увімк."),
    ("Wayland · Compositor", "Wayland · композитор"),
    ("No libinput driver", "Без драйвера libinput"),
    ("EPP ON", "EPP увімк."),
    ("Flat 1:1", "Лінійно 1:1"),
    ("Flat", "Лінійно"),
    ("scaled", "масштаб"),
    ("speed", "швидк."),
    ("Unknown", "Невідомо"),
];

impl MouseAccelState {
    pub fn unknown() -> Self {
        Self::Unknown { detail: "Unknown".into() }
    }

    /// An XWayland server: the compositor owns acceleration and XWayland does not expose it.
    pub fn wayland() -> Self {
        Self::Unknown { detail: "Wayland · Compositor".into() }
    }

    /// From libinput's X properties: `profile` is `libinput Accel Profile Enabled`, one byte
    /// each for `adaptive`, `flat` and (libinput 1.23+) `custom` (`None` when the device has no
    /// such property: not a libinput pointer); `speed` is `libinput Accel Speed` (−1 … 1).
    pub fn from_libinput(profile: Option<&[u8]>, speed: Option<f32>) -> Self {
        let Some(p) = profile else {
            return Self::Unknown { detail: "No libinput driver".into() };
        };
        let on = |i: usize| p.get(i).is_some_and(|&b| b != 0);
        if on(0) {
            Self::AccelOn { detail: "Adaptive Accel ON".into() }
        } else if on(2) {
            Self::AccelOn { detail: "Custom Accel ON".into() }
        } else if on(1) {
            match speed.filter(|v| v.is_finite()) {
                Some(v) if v.abs() >= SPEED_EPS => Self::Scaled { detail: format!("Flat · speed {v:+.2}") },
                _ => Self::Flat { detail: "Flat 1:1 · 0.00".into() },
            }
        } else {
            Self::unknown()
        }
    }

    /// From `SPI_GETMOUSE` (`epp` = `params[2] != 0`) and `SPI_GETMOUSESPEED` (1 … 20).
    pub fn from_windows(epp: bool, speed: u32) -> Self {
        if epp {
            return Self::AccelOn { detail: "EPP ON".into() };
        }
        if speed == WIN_SPEED_1TO1 {
            return Self::Flat { detail: "Flat 1:1 · 6/11".into() };
        }
        // The slider's 11 notches are speeds 1, 2, 4, …, 20; others come from the registry.
        let notch = match speed {
            1 => Some(1),
            2..=20 if speed.is_multiple_of(2) => Some(speed / 2 + 1),
            _ => None,
        };
        match notch {
            Some(n) => Self::Scaled { detail: format!("Flat · {n}/11 scaled") },
            None => Self::Scaled { detail: format!("Flat · {speed}/20 scaled") },
        }
    }

    /// Stable id for JSON: `flat`, `accel_on`, `scaled`, `unknown`.
    pub fn key(&self) -> &'static str {
        match self {
            Self::Flat { .. } => "flat",
            Self::AccelOn { .. } => "accel_on",
            Self::Scaled { .. } => "scaled",
            Self::Unknown { .. } => "unknown",
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            Self::Flat { detail } | Self::AccelOn { detail } | Self::Scaled { detail } | Self::Unknown { detail } => detail,
        }
    }

    /// `None` for [`MouseAccelState::Unknown`] (drawn muted).
    pub fn tone(&self) -> Option<Tone> {
        match self {
            Self::Flat { .. } => Some(Tone::Good),
            Self::Scaled { .. } => Some(Tone::Warn),
            Self::AccelOn { .. } => Some(Tone::Bad),
            Self::Unknown { .. } => None,
        }
    }

    /// The detail in `lang` (English, or Ukrainian for `uk`).
    pub fn text(&self, lang: &str) -> String {
        let mut out = self.detail().to_string();
        if crate::strings::is_uk(lang) {
            for (en, uk) in UK {
                if out.contains(en) {
                    out = out.replace(en, uk);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libinput_properties_map_to_the_state() {
        let flat = MouseAccelState::from_libinput(Some(&[0, 1][..]), Some(0.0));
        assert_eq!(flat, MouseAccelState::Flat { detail: "Flat 1:1 · 0.00".into() });
        assert_eq!(flat.tone(), Some(Tone::Good));
        // libinput stores −0.0 / tiny floats for a centred slider.
        assert!(matches!(MouseAccelState::from_libinput(Some(&[0, 1][..]), Some(-0.001)), MouseAccelState::Flat { .. }));
        assert!(matches!(MouseAccelState::from_libinput(Some(&[0, 1][..]), None), MouseAccelState::Flat { .. }));
        let scaled = MouseAccelState::from_libinput(Some(&[0, 1][..]), Some(0.35));
        assert_eq!(scaled.detail(), "Flat · speed +0.35");
        assert_eq!(scaled.tone(), Some(Tone::Warn));
        assert_eq!(MouseAccelState::from_libinput(Some(&[0, 1][..]), Some(-0.5)).detail(), "Flat · speed -0.50");
        let adaptive = MouseAccelState::from_libinput(Some(&[1, 0][..]), Some(0.0));
        assert_eq!(adaptive.detail(), "Adaptive Accel ON");
        assert_eq!(adaptive.tone(), Some(Tone::Bad));
        assert_eq!(MouseAccelState::from_libinput(None, None).tone(), None);
        // libinput 1.23+: a third byte for the custom profile; a custom curve is acceleration.
        assert_eq!(MouseAccelState::from_libinput(Some(&[0, 0, 1]), Some(0.0)).detail(), "Custom Accel ON");
        assert!(matches!(MouseAccelState::from_libinput(Some(&[0, 1, 0]), Some(0.0)), MouseAccelState::Flat { .. }));
        assert!(matches!(MouseAccelState::from_libinput(Some(&[0, 0, 0]), None), MouseAccelState::Unknown { .. }));
        assert_eq!(MouseAccelState::wayland().detail(), "Wayland · Compositor");
    }

    #[test]
    fn windows_epp_and_speed_map_to_the_state() {
        assert_eq!(MouseAccelState::from_windows(false, 10), MouseAccelState::Flat { detail: "Flat 1:1 · 6/11".into() });
        assert_eq!(MouseAccelState::from_windows(true, 10), MouseAccelState::AccelOn { detail: "EPP ON".into() });
        assert_eq!(MouseAccelState::from_windows(false, 14).detail(), "Flat · 8/11 scaled");
        assert_eq!(MouseAccelState::from_windows(false, 1).detail(), "Flat · 1/11 scaled");
        assert_eq!(MouseAccelState::from_windows(false, 20).detail(), "Flat · 11/11 scaled");
        assert_eq!(MouseAccelState::from_windows(false, 7).detail(), "Flat · 7/20 scaled");
        assert_eq!(MouseAccelState::from_windows(false, 7).tone(), Some(Tone::Warn));
    }

    #[test]
    fn every_detail_reads_in_ukrainian() {
        let all = [
            MouseAccelState::from_libinput(Some(&[0, 1][..]), Some(0.0)),
            MouseAccelState::from_libinput(Some(&[0, 1][..]), Some(0.35)),
            MouseAccelState::from_libinput(Some(&[1, 0][..]), None),
            MouseAccelState::from_libinput(None, None),
            MouseAccelState::from_libinput(Some(&[0, 0, 1]), None),
            MouseAccelState::wayland(),
            MouseAccelState::unknown(),
            MouseAccelState::from_windows(false, 10),
            MouseAccelState::from_windows(true, 10),
            MouseAccelState::from_windows(false, 14),
            MouseAccelState::from_windows(false, 7),
        ];
        let want = [
            "Лінійно 1:1 · 0.00",
            "Лінійно · швидк. +0.35",
            "Адаптивна увімк.",
            "Без драйвера libinput",
            "Власна крива увімк.",
            "Wayland · композитор",
            "Невідомо",
            "Лінійно 1:1 · 6/11",
            "EPP увімк.",
            "Лінійно · 8/11 масштаб",
            "Лінійно · 7/20 масштаб",
        ];
        for (s, w) in all.iter().zip(want) {
            assert_eq!(s.text("uk"), w);
            assert_eq!(s.text("en"), s.detail());
        }
    }
}
