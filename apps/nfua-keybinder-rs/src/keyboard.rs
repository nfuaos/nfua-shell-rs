//! Full-size ANSI keyboard geometry in key units (1 u = one letter key), plus extra media strip.
//! 1:1 port of `nfua_keybinder/keyboard.py`.

use crate::xkb::Keymap;
use std::collections::{BTreeSet, HashMap, HashSet};

pub const WIDTH: f32 = 22.5;
pub const EXTRA_Y: f32 = -1.35;
pub const HEIGHT: f32 = 6.25;

pub const EXTRA_DEFAULT: &[&str] = &[
    "XF86AudioMute",
    "XF86AudioLowerVolume",
    "XF86AudioRaiseVolume",
    "XF86AudioPrev",
    "XF86AudioPlay",
    "XF86AudioNext",
];

#[derive(Debug, Clone)]
pub struct KeyDef {
    pub name: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub extra: bool,
    pub keysym: Option<String>,
}

enum RowItem {
    Unit(&'static str),
    Wide(&'static str, f32),
    Placed(f32, &'static str, f32, f32),
}

pub fn board() -> Vec<KeyDef> {
    use RowItem::*;
    let rows: &[(f32, &[RowItem])] = &[
        (
            0.0,
            &[
                Placed(0.0, "ESC", 1.0, 1.0),
                Placed(2.0, "FK01", 1.0, 1.0),
                Placed(3.0, "FK02", 1.0, 1.0),
                Placed(4.0, "FK03", 1.0, 1.0),
                Placed(5.0, "FK04", 1.0, 1.0),
                Placed(6.5, "FK05", 1.0, 1.0),
                Placed(7.5, "FK06", 1.0, 1.0),
                Placed(8.5, "FK07", 1.0, 1.0),
                Placed(9.5, "FK08", 1.0, 1.0),
                Placed(11.0, "FK09", 1.0, 1.0),
                Placed(12.0, "FK10", 1.0, 1.0),
                Placed(13.0, "FK11", 1.0, 1.0),
                Placed(14.0, "FK12", 1.0, 1.0),
                Placed(15.25, "PRSC", 1.0, 1.0),
                Placed(16.25, "SCLK", 1.0, 1.0),
                Placed(17.25, "PAUS", 1.0, 1.0),
            ],
        ),
        (
            1.25,
            &[
                Unit("TLDE"),
                Unit("AE01"),
                Unit("AE02"),
                Unit("AE03"),
                Unit("AE04"),
                Unit("AE05"),
                Unit("AE06"),
                Unit("AE07"),
                Unit("AE08"),
                Unit("AE09"),
                Unit("AE10"),
                Unit("AE11"),
                Unit("AE12"),
                Wide("BKSP", 2.0),
                Placed(15.25, "INS", 1.0, 1.0),
                Placed(16.25, "HOME", 1.0, 1.0),
                Placed(17.25, "PGUP", 1.0, 1.0),
                Placed(18.5, "NMLK", 1.0, 1.0),
                Placed(19.5, "KPDV", 1.0, 1.0),
                Placed(20.5, "KPMU", 1.0, 1.0),
                Placed(21.5, "KPSU", 1.0, 1.0),
            ],
        ),
        (
            2.25,
            &[
                Wide("TAB", 1.5),
                Unit("AD01"),
                Unit("AD02"),
                Unit("AD03"),
                Unit("AD04"),
                Unit("AD05"),
                Unit("AD06"),
                Unit("AD07"),
                Unit("AD08"),
                Unit("AD09"),
                Unit("AD10"),
                Unit("AD11"),
                Unit("AD12"),
                Wide("BKSL", 1.5),
                Placed(15.25, "DELE", 1.0, 1.0),
                Placed(16.25, "END", 1.0, 1.0),
                Placed(17.25, "PGDN", 1.0, 1.0),
                Placed(18.5, "KP7", 1.0, 1.0),
                Placed(19.5, "KP8", 1.0, 1.0),
                Placed(20.5, "KP9", 1.0, 1.0),
                Placed(21.5, "KPAD", 1.0, 2.0),
            ],
        ),
        (
            3.25,
            &[
                Wide("CAPS", 1.75),
                Unit("AC01"),
                Unit("AC02"),
                Unit("AC03"),
                Unit("AC04"),
                Unit("AC05"),
                Unit("AC06"),
                Unit("AC07"),
                Unit("AC08"),
                Unit("AC09"),
                Unit("AC10"),
                Unit("AC11"),
                Wide("RTRN", 2.25),
                Placed(18.5, "KP4", 1.0, 1.0),
                Placed(19.5, "KP5", 1.0, 1.0),
                Placed(20.5, "KP6", 1.0, 1.0),
            ],
        ),
        (
            4.25,
            &[
                Wide("LFSH", 2.25),
                Unit("AB01"),
                Unit("AB02"),
                Unit("AB03"),
                Unit("AB04"),
                Unit("AB05"),
                Unit("AB06"),
                Unit("AB07"),
                Unit("AB08"),
                Unit("AB09"),
                Unit("AB10"),
                Wide("RTSH", 2.75),
                Placed(16.25, "UP", 1.0, 1.0),
                Placed(18.5, "KP1", 1.0, 1.0),
                Placed(19.5, "KP2", 1.0, 1.0),
                Placed(20.5, "KP3", 1.0, 1.0),
                Placed(21.5, "KPEN", 1.0, 2.0),
            ],
        ),
        (
            5.25,
            &[
                Wide("LCTL", 1.25),
                Wide("LWIN", 1.25),
                Wide("LALT", 1.25),
                Wide("SPCE", 6.25),
                Wide("RALT", 1.25),
                Wide("RWIN", 1.25),
                Wide("COMP", 1.25),
                Wide("RCTL", 1.25),
                Placed(15.25, "LEFT", 1.0, 1.0),
                Placed(16.25, "DOWN", 1.0, 1.0),
                Placed(17.25, "RGHT", 1.0, 1.0),
                Placed(18.5, "KP0", 2.0, 1.0),
                Placed(20.5, "KPDL", 1.0, 1.0),
            ],
        ),
    ];

    let mut out = Vec::with_capacity(104);
    for &(y, items) in rows {
        let mut x = 0.0f32;
        for item in items {
            match *item {
                Unit(name) => {
                    out.push(KeyDef {
                        name: name.to_string(),
                        x,
                        y,
                        w: 1.0,
                        h: 1.0,
                        extra: false,
                        keysym: None,
                    });
                    x += 1.0;
                }
                Wide(name, w) => {
                    out.push(KeyDef {
                        name: name.to_string(),
                        x,
                        y,
                        w,
                        h: 1.0,
                        extra: false,
                        keysym: None,
                    });
                    x += w;
                }
                Placed(kx, name, w, h) => {
                    out.push(KeyDef {
                        name: name.to_string(),
                        x: kx,
                        y,
                        w,
                        h,
                        extra: false,
                        keysym: None,
                    });
                }
            }
        }
    }
    out
}

pub fn all_keys() -> HashSet<String> {
    board().into_iter().map(|k| k.name).collect()
}

pub fn extra_strip(keymap: Option<&Keymap>, bound_keys: &BTreeSet<String>) -> Vec<KeyDef> {
    let mut names: Vec<String> = Vec::new();
    let mut syms: HashMap<String, String> = HashMap::new();
    let mut seen_syms: HashSet<String> = HashSet::new();

    for &s in EXTRA_DEFAULT {
        if let Some(km) = keymap {
            let ks = km.find(s);
            if let Some(first) = ks.first() {
                names.push(first.clone());
                syms.insert(first.clone(), s.to_string());
                seen_syms.insert(s.to_string());
            }
        }
    }

    let on_board = all_keys();
    for k in bound_keys {
        if !on_board.contains(k) && !names.contains(k) {
            if let Some(s) = k.strip_prefix("sym:") {
                if seen_syms.contains(s) {
                    continue;
                }
                seen_syms.insert(s.to_string());
                syms.insert(k.clone(), s.to_string());
            } else if let Some(km) = keymap {
                if let Some(s) = km.sym(k, 0, 0) {
                    if seen_syms.contains(s) {
                        continue;
                    }
                    seen_syms.insert(s.to_string());
                    syms.insert(k.clone(), s.to_string());
                }
            }
            names.push(k.clone());
        }
    }

    let mut x = (WIDTH - names.len() as f32).max(0.0);
    let mut out = Vec::with_capacity(names.len());
    for n in names {
        let keysym = syms.get(&n).cloned();
        out.push(KeyDef {
            name: n,
            x,
            y: EXTRA_Y,
            w: 1.0,
            h: 1.0,
            extra: true,
            keysym,
        });
        x += 1.0;
    }
    out
}
