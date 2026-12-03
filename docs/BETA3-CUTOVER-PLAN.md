# Beta 3.0 cutover plan

State of branch `beta3.0-integration` on 2026-12-03, based on `main` `a3c3478`. Nothing here is installed
or live. Facts marked *target* or *estimate* were not measured.

## 1. What is merged

| Branch | Commit | Content |
|---|---|---|
| `feat/nfua-wm` | `3f6ba2a` | `apps/nfua-wm-rs`: uncomposited window manager, selective compositing |
| `feat/nfua-session` | `c0123c7` | `apps/nfua-session-rs`: `nfua-sessiond` (XSETTINGS, hotkeys, supervisor) |
| `feat/nfua-replay` | `3cd1198` | `apps/nfua-overlay-rs`: GPU instant replay |
| `feat/nfua-eac-preflight` | `cbd66b9` | `apps/nfua-syscheck-rs`: 7-point anti-cheat readiness list |

Conflicts: the workspace member list and the README app list, both sides kept.

**Not merged: `feat/nfua-helperd` (`3bf0088`).** A trial merge conflicts only in `Cargo.toml` (member list).

Integration fixes:

- `nfua-common-rs` `FileWatcher`: re-arming removed every watch, the kernel answered each removal with
  `IN_IGNORED`, and that caused the next re-arm, for ever. Events of unknown descriptors are now skipped, and
  re-arming keeps healthy watches, so it queues no events and loses none. `nfua-macros` re-armed after every
  event and hit this on any settings change. Two new tests; both fail on the old code.
- Live test displays moved to `:150` and up (`nfua-wm` `:252`+, `nfua-sessiond` `:260`+).

## 2. Verification

`cargo test`, isolated home / runtime folder / bus, no `DISPLAY`: **365 passed, 0 failed, 0 ignored, 0 warnings**.

| Crate | Tests | Crate | Tests |
|---|---|---|---|
| `nfua-common-rs` | 74 | `nfua-syscheck-rs` | 27 |
| `nfua-wm-rs` | 104 | `nfua-taskbar-rs` | 41 |
| `nfua-session-rs` | 32 | `nfua-actioncenter-rs` | 15 |
| `nfua-overlay-rs` | 37 | `nfua-desktop-rs` | 35 |

Also: `nfua-macros-rs` + `nfua-shell-bin` 13 passed; `cargo check --workspace --all-targets` without warnings.
The other crates that use `FileWatcher` were compiled, their tests were not run.

Smoke test `bench/beta3_smoke.py` with the release binaries on hidden Xvfb `:152`: **17/17**, with
`--fallback` **20/20**. It covers `WM_S0` + `_XSETTINGS_S0` + `RESOURCE_MANAGER` side by side, a replaced
settings folder (both follow, then 0 wakeups in 2 s), exit code 0, 0 leftover processes, and
`xfwm4 --replace` taking over from `nfua-wm` and back with the same client window.

## 3. Release binaries

Built with `--remap-path-prefix`, stripped. "Gate B" here is only the home-path string scan, not the ISO's
full gate.

| Binary | Bytes | Home paths |
|---|---|---|
| `nfua-wm` | 1,877,552 | 0 |
| `nfua-sessiond` | 976,784 | 0 |
| `nfua-shell-bin` | 44,416,840 | 0 |

`nfua-wm` and `nfua-sessiond` are separate programs, not applets of `nfua-shell-bin` (85 applets).

## 4. ISO diet: what drops and what it saves

Computed from the Beta 2.0 manifest (1,223 packages; standard ISO 1,871,779,840 B, NVIDIA 2,201,716,736 B).
`.deb` size stands in for the compressed size in the image, so the savings are *estimates*.

| Step | Packages | Compressed | Installed | Needs |
|---|---|---|---|---|
| A. Xfce | 20: `xfwm4` `xfce4-session` `xfce4-settings` `xfconf` `xfce4-terminal` `xfce4-helpers` `exo-utils` `gir1.2-xfconf-0`, libs `exo` `garcon` `xfce4ui` `xfce4util` `xfce4windowing` `xfconf` `utempter` | 3.3 MB | 19 MiB | `nfua-wm`, `nfua-sessiond`, section 5 |
| B. Python GUI libraries (with A) | 15 more: `python3-pyqt6` `.sip` `-pil` `-psutil` `-xdg` `-cairo` `-dbus` `-venv`, `gir1.2-wnck-3.0` `gir1.2-vte-2.91` and their libs | 4.5 MB | 23 MiB | all Python NFUA apps gone |
| C. Python code of the NFUA apps | 75 packages | at most 23 MB | at most 58 MiB | complete helperd; data files the Rust apps use must move first |

**All three: at most about 31 MB, under 2 % of the ISO.** New binaries (about 3 MB plus helperd, before
compression) come off that.

Cannot drop:

- `python3` itself: `netplan.io`, `ufw`, `sudo-rs`, `power-profiles-daemon`, `ubuntu-drivers-common`,
  Calamares and `wsdd` need it. `python3-gi` stays for `power-profiles-daemon` and `ubuntu-drivers-common`.
- Qt 6: Calamares, `qt6ct` and the KDE libraries need it.

The real weight is firmware: 19 packages, 694 MB compressed. Candidates to check for an amd64 desktop:
`linux-firmware-qualcomm-misc` (167 MB), `-mellanox-spectrum` (62), `-marvell-prestera` (33), `-qlogic` (7),
`-netronome` (6): up to 275 MB. Check the file lists first; some may serve laptops with such chips.

## 5. Blockers before any package is dropped

1. **`nfua-helperd` is not complete.** Wave 3 is open (`Install1`, `DiskMgmt1`, `HwSetup1`, `Gpu1`,
   `ChargeLimit1`, `Locale1`), `Firewall1` has methods that are only declared, `Restore1` still needs the old
   helper's boot step, package hook and timer, and the real programs were never run. Its
   `MIGRATION-MAP.md` is the list. Steps B and C wait for it.
2. **`nfua-sessiond` does not replace all of `xfsettingsd`.** It has no display layout, keyboard layout /
   repeat or pointer settings. Find a new owner for each.
3. **Rust apps still call Xfce programs:**
   - `xfconf-query` (at least): settings, welcome, sound, presets, keybinder, alttab, actioncenter, sysprop, syscheck,
     window-memory, voice, `nfua-shell`.
   - `xfce4-session-logout`: taskbar, startmenu, cad, taskmgr, sysprop. Use `nfua-sessiond --logout` /
     `--reboot` / `--poweroff`, otherwise the user cannot sign out.
   - `xfce4-terminal`: explorer, startmenu, taskbar, commander, voice. Check that `nfua-terminal` comes first.
4. **No automatic window manager fallback after crashes.** `nfua-sessiond` picks `xfwm4` only when `nfua-wm`
   is not installed. After `restart_limit` (8) crashes in a row it gives up and leaves the session without
   one. Wanted: try `xfwm4` next.
5. **Package dependencies:** 12 NFUA packages depend on `xfconf`, `xfwm4`, `xfce4-session` or
   `xfce4-settings` (`nfua-session`, `-settings`, `-theme`, `-cad`, `-edge-grab`, `-alttab`, `-desktop`,
   `-keybinder`, `-presets`, `-welcome`, `-voice`, `-dictate`) and `nfua-taskbar` on `gir1.2-xfconf-0`.

## 6. Cutover checklist

Order matters; stop at the first failure. Everything first in a virtual machine.

1. [ ] Merge this branch, then helperd. Full workspace tests, smoke test, release scan again.
2. [ ] ISO hook `16-nfua-rust.sh`: also ship `nfua-wm` and `nfua-sessiond`. It refuses a binary older than
       the repository's HEAD, so rebuild after the last commit.
3. [ ] **Beta 3.0 keeps Xfce installed** (costs 3.3 MB) as fallback. Add a separate login entry for
       `nfua-sessiond --start`; leave the present `nfua.desktop` and `xfce.desktop` alone.
4. [ ] VM: sign in, sign out, restart, power off, lock, hotkeys (import of old shortcuts), 100 / 150 / 200 %,
       two monitors, suspend, crash of each supervised service, update from Beta 2.0.
5. [ ] Real hardware: NVIDIA, AMD, Intel; full-screen games, VRR, Steam, Epic, anti-cheat titles.
6. [ ] Clear blockers 2 to 5, then make the new session the default.
7. [ ] helperd: one bus service at a time, as its migration map says.
8. [ ] One release later: step A, then B and C. Add the dropped packages to `never.list`, build, read the
       manifest difference, run the ISO gates.
9. [ ] Measure idle RAM (below) and the ISO size, and replace the estimates here.

## 7. Idle RAM: *target* below 600 MB

Not measured yet. The session brief expects 40 to 50 MB from `xfce4-session`, `xfsettingsd` and `xfconfd`.
Measured here, at 4K and 200 % on Xvfb with one window: `nfua-wm` 13 to 15 MB RSS (about 4 MB PSS),
`nfua-sessiond --xsettings-only` 3 MB RSS (about 1 MB PSS).

Measure in a 4 GB virtual machine, standard ISO, 3 minutes after sign-in, no window open: `MemTotal -
MemAvailable`, and the PSS sum per process. Once with Beta 2.0, once with this session.

## 8. Fallback

| Problem | Way back |
|---|---|
| `nfua-wm` misbehaves | `xfwm4 --replace --compositor=off` in a terminal. `nfua-wm` ends with 0 and releases all windows. Back: `nfua-wm --replace`. Tested on `:152`. |
| `nfua-wm` keeps crashing | `nfua-sessiond --set window_manager xfwm4`, then sign out and in |
| XSETTINGS wrong | stop `nfua-sessiond --xsettings-only`, start `xfsettingsd --replace`. Not tested. |
| New session does not start | Pick `xfce.desktop` on the login screen, or from a text console set LightDM's `user-session=xfce`. Not tested. |

`xfce.desktop` belongs to the package `xfce4-session`: **removing that package removes the last row.** `xfwm4`
also needs `xfconf`. So keep `xfwm4`, `xfconf`, `xfce4-session` and `xfce4-settings` until the new session has
been the default for one full release without a fallback report.
