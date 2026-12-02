# NFUA Rust Lab (`nfua-rust-lab`)

Isolated Cargo workspace for building `nfua-common-rs` and parallel drop-in Rust rewrites of NFUA OS's always-on resident shell daemons, verified via strict A/B benchmarks (memory, cold start, wake-to-paint latency, subprocess count, and 200% HiDPI visual parity) against the Python reference implementations without touching the live desktop or main repos.

## Workspace Layout

- `crates/nfua-common-rs/` — Shared core library mirroring `nfua_common`:
  - `paths`: XDG config/data/cache/state/runtime paths (`~/.config/nfua/<app>`, `$XDG_RUNTIME_DIR`), app name validation, and automation-session gate.
  - `config`: Atomic temp+fsync+rename JSON read/write, `flock`-serialized `merge_write`, `(mtime, size, ino)` change signature, `.lastgood` recovery on corrupt JSON.
  - `theme`: `~/.config/nfua/shell/theme.json` (`apps`/`shell` dark/light mode, `#rrggbb` accent, WCAG contrast) and `~/.config/nfua/shell/fonts.json` (`smoothing`: `off`/`on`).
  - `assets`: User icon-slot PNG resolution (`~/.config/nfua/shell/icons.json` + `$NFUA_ASSETS_DIR` / asset roots) and icon-theme PNG fallback.
  - `inotify`: Pure-`libc` non-blocking Linux `inotify` directory watcher for single-threaded `poll(2)` loops.
  - `ipc`: Single-instance `flock` + OFD holder mark (`lock_pid`), non-blocking Unix domain socket line server/client (`PING`->`PONG`, `SO_PEERCRED`, >107-byte path reachability).
  - `cli`: Reusable key table (`Bool`, `Int`, `Num`, `Word`, `Text`, `Names`, `ReadOnly`, `Action`), `--status`, `--get`, `--set`, `--keys [--json]`, and daemon `serve_hook`.
  - `x11`: Pure-Rust `x11rb` helpers (`app_scale`, `compositor_running`, `_NET_WORKAREA`, RandR primary monitor) plus compile-time leak-proof RAII `KeyboardGrabGuard` / `PointerGrabGuard` implementing `Drop`.
  - `lockwatch`: Fail-closed session lock state detection (gated test override, verified live lockscreen PID markers, bounded logind `LockedHint` check with zero leaked subprocesses).
  - `protected`: Shell-wide critical/session process classifier matching `nfua_common/data/protected.txt` (PID 1, kernel threads, 15-byte `comm` & script-folder checks).
  - `text` *(Phase 0.5)*: Dual-mode FreeType + Fontconfig text engine (`dlopen("libfreetype.so.6")` + `dlopen("libfontconfig.so.1")`, zero `fontdb`/C-build deps) honoring `fonts.json` (`HardPixel` 0-grey-pixel 1-bit monochrome vs `Smooth` `FT_LOAD_TARGET_LIGHT` hintslight AA), NFUA font roles, physical-pixel HiDPI layout, Ukrainian Cyrillic fallback, and a 512-entry LRU glyph cache.
  - `shm_surface` *(Phase 0.5)*: Reusable 24-bit TrueColor X11 MIT-SHM backbuffer (`ShmSurface` with immediate `IPC_RMID`, chunked `PutImage` fallback, instant `release()` on hide), layout-independent `PhysicalKeys` (XKB group-0 keysyms for US + Ukrainian), and strict HiDPI `detect_scale_strict`.
  - `icon_loader` *(Stage C)*: Fast cached PNG + SVG icon loader resolving explicit paths, `icons.json` slots, `.desktop` `Icon=` entries, XDG icon themes, and smart aliases via bilinear premultiplied PNG scaling + pure-Rust `resvg` (`default-features = false`, zero `fontdb` bloat).
  - `context_menu` *(Stage 8B)*: Shared native X11 override-redirect right-click popup menu (`< 1 ms` open, drops SHM on close, Dark/Light theme, 200% HiDPI FreeType, icons, check/radio marks, nested `▸` submenus, keyboard nav, click-outside dismiss, RAII grab-leak-proof) wired into Desktop, Taskbar (including Win+X Power Menu), Start Menu, Explorer, and Terminal.
- `apps/nfua-osd-rs/` — Pilot #1 drop-in Volume, Brightness, Media & System OSD (`x11rb` + `tiny-skia` + `swash` + lazy `zbus`, zero Qt/GTK/C++ runtime bloat, single-threaded `poll(2)` loop with zero idle wakeups):
  - Live MPRIS D-Bus discovery/metadata/transport controls (`media prev|play|next|stop|pause`) + `$NFUA_OSD_MEDIA_STUB`.
  - Live `pactl subscribe` external volume watch while visible (RAII-reaped on hide/Drop, 0 leftover subprocesses) + 40 ms post-show re-read.
  - Live `inotify` watch on `theme.json`, `fonts.json`, `icons.json`, and taskbar `geometry.json`.
  - Custom icon-slot PNG resolution with tinting and crisp built-in vector glyph fallbacks.
  - Full CLI parity: `volume`, `brightness` (sysfs 5% floor + logind + DDC/CI), `--get-brightness`, `airplane`, `touchpad`, `screen-off`, `nightlight` (XRandR gamma daemon + crash-safe restore), `text`, `--status/--get/--set/--keys`, `--daemon`, `--quit`, `--restart`.
- `apps/nfua-searchd-rs/` — Pilot #2 drop-in unified Search Engine & Live `inotify` Indexer replacing `nfua-search`'s `searchd.py` + `indexer.py` in a single **747 KB** pure-Rust binary:
  - 100% Unix socket JSON-line wire compatibility (`search`, `ping`, `PING`->`PONG`, `home`, `opened`, streaming `find`, `covers`, `status`, `snippet`, `pause`, `rescan`, `rebuild`, `reload`, `forget`, `clear_history`, `quit`) + CLI subcommands & `--status/--get/--set/--keys/--quit/--once`.
  - Compact flat arena + `BTreeMap` prefix-searchable name & content postings index with symlink-loop & `st_dev` mount-boundary safety, secret-file exclusion, and instant `inotify` incremental updates for both indexed directories and XDG `.desktop` application folders (zero idle wakeups in `poll(2)`).
  - Full Ukrainian/Cyrillic case-folding, US↔UA/RU wrong-layout recovery, transliteration, camelCase splitting, path-spread scoring, infix/Damerau-Levenshtein typo fallback, usage-decay ranking, calculator & URL answers.
- `apps/nfua-watchers-rs/` — Pilot #3 drop-in suite of 6 headless background watcher daemons (total **6.62 MB** across 6 standalone binaries; combined idle RAM reduced from **234.06 MB → 20.27 MB RSS** / **111.65 MB → 7.88 MB PSS**, 0 sidecar subprocesses):
  - `nfua-fmproxy-rs`: `org.freedesktop.FileManager1` + `org.xfce.FileManager` / `org.xfce.Trash` D-Bus proxy.
  - `nfua-powerd-rs`: `nfua-power` logind block inhibitor + UPower + config `inotify` + CLI hooks daemon.
  - `nfua-lockscreend-rs`: fail-closed `nfua-lockscreen` daemon (`logind` `Lock`/`Unlock`/`PrepareForSleep`, `sleep` delay inhibitor, `io.github.nfuaos.LockScreen`, `was-locked` crash recovery, `Xss` idle probe).
  - `nfua-devicesd-rs`: `nfua-devices --watch` Avahi IPP/IPPS discovery + deduplicated `printers-seen.json` + native `zbus` notifications.
  - `nfua-steamwatch-rs`: `nfua-games --steam-watch` zero-polling `pidfd_open` + `inotify` Steam exit/wake watcher.
  - `nfua-evtwatch-rs`: zero-Qt, zero-sidecar `nfua-eventviewer` watcher using native `dlopen("libsystemd.so.0")` `sd_journal` + `poll(2)`, dedup, rate limiting, ignore rules, and native `zbus` alerts.
- `apps/nfua-alttab-rs/` — Pilot #4 drop-in Alt+Tab switcher & Task View (**812.2 KB** stripped LTO, zero Qt/GTK, idle RAM reduced from **91.49 MB → 13.16 MB RSS** / **41.85 MB → 6.37 MB PSS**, cold start **9.84× faster**):
  - Built on `nfua-common-rs::{text, shm_surface}` with exact `nfua-alttab` panel geometry, EWMH window enumeration & MRU ordering, XRender server-side scaled live thumbnail capture, compile-time leak-proof RAII `ActiveKeyboardGrab` (`R24` proof), fail-closed `LockWatch`, physical X11 keycode navigation (US + Ukrainian), instant SHM release on hide, and live `inotify` reload of `fonts.json` & `config.json`.
- `apps/nfua-cad-rs/`, `apps/nfua-presets-rs/`, `apps/nfua-snip-rs/`, `apps/nfua-clipboard-rs/` — Pilot #5 suite of 4 interactive overlay/utility daemons (total **3.42 MB** across 4 standalone binaries; combined idle RAM reduced from **339.04 MB → 36.74 MB RSS** / **135.60 MB → 10.09 MB PSS**, cold start **8.31× faster**):
  - `nfua-cad-rs`: Fullscreen Ctrl+Alt+Del page with XInput2 raw-mode fallback, `XRes` PID attribution, `protected` safety enforcement, RAII keyboard/pointer grabs, and instant SHM drop on hide.
  - `nfua-presets-rs`: Split Arc Blades radial preset wheel (`tiny-skia` antialiased blades & glowing rim arcs, 1-bit `XShape` circular mask + screen-under blend, RAII keyboard/pointer grabs, instant SHM drop).
  - `nfua-snip-rs`: Instant 4K MIT-SHM screenshot & color-picker daemon with **R12 grab-safe delay** (`XQueryPointer`/`XQueryKeymap` polling over foreign grabs), atomic PNG save, X11 `CLIPBOARD` ownership, `--full`, fail-closed `LockWatch`, and immediate 4K frame + `malloc_trim(0)` drop (**74.69 → 9.05 MB** post-4K idle RSS).
  - `nfua-clipboard-rs`: Zero-polling `XFixes` clipboard history manager (`index.json` disk-format compatible) + searchable Dark/Light dual-mode FreeType flyout (Latin + Ukrainian Cyrillic), pin/clear, RAII grab, and instant SHM drop on hide.
- `apps/nfua-desktop-rs/`, `apps/nfua-actioncenter-rs/` — Pilot #6A drop-in 4K Desktop Shell & Notification Server / Action Center (total **2.81 MB** across 2 standalone binaries; combined idle RAM reduced from **257.40 MB → 51.16 MB RSS** / **141.61 MB → 21.52 MB PSS** on fresh 4K Xvfb):
  - `nfua-desktop-rs`: Single 4K MIT-SHM `_NET_WM_WINDOW_TYPE_DESKTOP` backbuffer with streaming PNG decode + `malloc_trim(0)` (**40.98 MB** RSS / **18.31 MB** PSS at 4K), live `inotify` `~/Desktop` icon grid with shadowed dual-mode FreeType labels (Latin + Ukrainian Cyrillic), marquee selection, `Alt+C` hide/show, and **R18 Slow Ambient Hue-Shift Wallpaper** (`wallpaper_hue_shift`: `off`|`slow`|`medium`|`fast`, Rodrigues Q14 RGB rotation over non-black `bbox` in **5.75 ms p50**, auto-pausing to `0.00%` CPU when covered or locked).
  - `nfua-actioncenter-rs`: Native `zbus` `org.freedesktop.Notifications` server + bottom-right toast popups + right-edge Action Center panel (cards, `Clear all`, `Expand`/`Collapse` quick-action tiles, brightness slider, Focus Assist / DND), non-blocking `pipe2` wakeup to single-threaded `poll(2)`, RAII keyboard grab, fail-closed `LockWatch`, and instant SHM drop on hide (**112.34 → 10.18 MB** RSS, **59.60 → 3.21 MB** PSS).
- `apps/nfua-startmenu-rs/`, `apps/nfua-taskbar-rs/` — Pilot #6B drop-in Start Menu & X11 Dock Taskbar (total **2.25 MB** across 2 standalone binaries; combined idle RAM reduced from **244.27 MB → 20.51 MB RSS** / **110.11 MB → 6.22 MB PSS**, cold start **22.92× faster**):
  - `nfua-startmenu-rs`: Dual layouts built-in (`layout = classic | modern`, R36) with R35 size presets (`compact | normal | large`), `NFUA OS Links` pinned at the bottom above `Back` with 6 colourful non-monochrome icons, R17 pure-`libc` `inotify` zero-delay app & icon reload, native `searchd` Unix socket client (Latin + Ukrainian Cyrillic), RAII keyboard grab, fail-closed `LockWatch`, and instant SHM drop + `malloc_trim(0)` on hide (**110.43 → 9.49 MB** RSS, **1.69 ms p50** open-to-painted).
  - `nfua-taskbar-rs`: Native `_NET_WM_WINDOW_TYPE_DOCK` + `_NET_WM_STRUT_PARTIAL` MIT-SHM taskbar (`style = classic | modern`, `alignment = left | center`, `size = small | normal | large`, Dark/Light + Accent), strict 90-degree sharp 3×3 NFUA Start logo with `--logo-state` + radial glow, **R13 guaranteed 0 px search-box gap**, **R25 Taskbar Wall** amber retention for withdrawn live-PID game windows, real PNG/SVG icons, locale `DD.MM.YYYY` clock, atomic `geometry.json`, and live EWMH redraw in **1.05 ms p50** (**133.84 → 11.02 MB** RSS).
- `apps/nfua-taskmgr-rs/`, `apps/nfua-photoviewer-rs/` — Pilot #7 drop-in Always-On Task Manager & On-Demand Photo Viewer:
  - `nfua-taskmgr-rs`: **980.6 KB** stripped LTO always-on background tray daemon (**3.42 MB** hidden startup RSS / **1.10 MB** PSS vs C++/Qt6 **41.81 / 19.63 MB**; **9.35 / 2.42 MB** post-show/hide after SHM drop + `malloc_trim(0)`), 1 Hz 60-second rolling ring buffers (CPU/per-core, RAM/Swap, Disk, Network, GPU sysfs), Processes / Performance / Startup / Details tabs, and `protected` kill guard.
  - `nfua-photoviewer-rs`: **2.23 MB** on-demand viewer (**0.00 MB** idle vs Python `~178 MB` resident; **51.77 MB** RSS / **40.02 MB** PSS active on 4K PNG vs Python `142.32 / 81.81 MB`; 4K cold open **186.68 ms**), supporting PNG, JPEG + EXIF orientation, WebP, GIF, BMP, ICO, and SVG (`resvg` zero-`fontdb`).
- `apps/nfua-project-rs/`, `apps/nfua-search-ui-rs/`, `apps/nfua-polkit-agent-rs/`, `apps/nfua-network-agent-rs/`, `apps/nfua-phonelink-rs/` — Stage 8A final 5 always-on background daemons (**527 MB → 19.03 MB startup RSS / 7.66 MB PSS**, **27.7× smaller**, every UI daemon drops SHM + `malloc_trim(0)` on hide):
  - `nfua-project-rs`: Native Win+P Display Switcher right-edge flyout (`x11rb` RandR + crisp monitor-layout schematics; **3.43 MB** startup RSS).
  - `nfua-search-ui-rs`: Native Win+S Search UI daemon talking directly to `searchd` Unix socket + `IconLoader` PNG/SVG icons + built-in math calc (**3.84 MB** startup RSS, **0.01 ms** query).
  - `nfua-polkit-agent-rs`: Native `zbus` `org.freedesktop.PolicyKit1.AuthenticationAgent` + masked password modal (**4.21 MB** startup RSS).
  - `nfua-network-agent-rs`: Native `zbus` `org.freedesktop.NetworkManager.SecretAgent` + Wi-Fi/VPN passphrase modal (**4.22 MB** startup RSS).
  - `nfua-phonelink-rs`: Native `zbus` `io.github.nfuaos.PhoneLink` + loopback TCP pairing/clipboard/notify daemon (**3.33 MB** RSS / **1.36 MB** PSS).
- `apps/nfua-explorer-rs/` — Stage 8B native File Explorer (**2.13 MB**, `opt-level = 3`, **0.00 MB** on-demand idle or **4.16 MB** optional `--daemon`, **10.79 ms** 10,000-file load, **26.09 MB** active RSS vs Python `163 MB`): multi-tab, Quick Access, live This PC `/proc/mounts` + `statvfs` drive bars, Details & Large Icons views, Trash, 1-click `.AppImage` Allow & Run, Properties modal, threaded Copy/Move progress overlay, `inotify` auto-refresh, and shared right-click `context_menu`.
- `apps/nfua-settings-rs/` — Stage 9 native Settings + Iconic Classic Control Panel > System (`--classic-system` / `--control-panel`, **1.98 MB**, `opt-level = 3`, **0.00 MB** idle, **25.96 MB** active RSS vs Python `148 MB`, **34.26 ms** cold open): all 12 Settings pages, Live Wallpapers Phase 2 controls, About w/ strict 90° 3×3 logo, NFUA Performance Index ELO Card, and **11.11 ms p50** native `mmap` + 8-way parallel `libc::memchr` Update & Security scanner (**67.3× faster** than `apt list --upgradable`!).
- `apps/nfua-terminal-rs/` — Stage 10 pure-Rust Terminal Emulator (**1.94 MB**, `opt-level = 3`, zero GTK / zero VTE, **0.00 MB** idle, **19.80 MB** active RSS / **7.59 MB** PSS vs Python GTK3/VTE `124.25 / 44.31 MB`, **19.94 ms** cold open, **1.17 ms** full-screen 200% HiDPI redraw, **65.31 ms** live PTY `seq 1 100000`): `libc::openpty` + VT100/ANSI/xterm-256/24-bit TrueColor + alt-screen + multi-tab + `Noto Mono` dual-mode FreeType + Ukrainian Cyrillic (`є і ї ґ`) + 10k scrollback + selection + `context_menu` + R26 local `~/.bash_history`/`$PATH` inline ghost-text autocomplete (auto-suppressed on password prompts).
- `apps/nfua-filedialog-rs/`, `apps/nfua-run-rs/`, `apps/nfua-notepad-rs/`, `apps/nfua-calc-rs/` — Pilot #11 Reflex & Portal Pack (all **0.00 MB** idle): native `zbus` `xdg-desktop-portal` FileChooser + CLI, classic `Win+R` Run dialog w/ PATH autocomplete, multi-tab Cyrillic Notepad w/ Find/Replace & undo/redo, and Standard/Scientific/Programmer Calculator w/ History tape.
- `apps/nfua-overlay-rs/`, `apps/nfua-gamemode-rs/`, `apps/nfua-games-rs/` — Pilot #12 Gaming Flagship Pack: zero-overhead `Alt+Z` gaming overlay (**2.56 MB** hidden RSS / **0.71 MB** PSS), **1.13 ms** Game Mode controller, and native Steam VDF/ACF + Heroic + Lutris Game Library w/ real Steam cover art, R22 random picker, and R23 1-click Apply & Play banner.
- `apps/nfua-install-rs/`, `apps/nfua-greeter-rs/` — Pilot #13 App Store & Boot-to-Login Pack: zero-copy `mmap` dpkg/Flatpak App Store (**2,568** pkgs scanned in **1.35 ms**, Craft Early Alpha / Gaming / Browsers / Essentials catalog) and native LightDM Login Greeter w/ blurred wallpaper, clock/date, and strict 90° cyan+gold 3×3 NFUA emblem.
- `apps/nfua-paint-rs/`, `apps/nfua-clock-rs/`, `apps/nfua-sticky-rs/`, `apps/nfua-sound-rs/` — Pilot #14 Creative & Desk Pack (all **0.00 MB** idle): 9-tool raster Paint w/ BFS flood fill & PNG/JPEG roundtrip, Pomodoro/Timer/Stopwatch/World Clock/Alarms, coloured Desktop Sticky Notes w/ atomic JSON auto-save, and `mmsys.cpl` Sound dialog.
- `bench/ab_pilot7_bench.py` .. `bench/ab_pilot14_bench.py` — Reproducible isolated 4K Xvfb (`:120..:199`) A/B & visual verification harnesses for Pilots #7–#14, Live Wallpapers, and Visual Polish.
- `bench/ab_bench.py` — Reproducible A/B benchmark harness for Pilot #1 (`nfua-osd` vs `nfua-osd-rs`) on a private hidden `Xvfb` (`:120..:199`, `3840x2160x24`, 200% HiDPI, isolated `HOME`/`XDG_RUNTIME_DIR`, `prlimit --core=1:1`).
- `bench/ab_search_bench.py` — Reproducible 50,000-file isolated A/B benchmark for Pilot #2 (`nfua-search` vs `nfua-searchd-rs`), saved in `bench/out/search/results.json`.
- `bench/ab_watchers_bench.py` — Reproducible combined 6-watcher isolated A/B benchmark for Pilot #3 (`bench/out/watchers/results.json`).
- `bench/ab_alttab_bench.py` — Reproducible 200% HiDPI A/B benchmark & dual-mode (`smoothing=off` / `smoothing=on`) side-by-side screenshot harness for Pilot #4 (`bench/out/alttab/results.json`, `compare_alttab_hard.png`, `compare_alttab_smooth.png`).
- `bench/ab_pilot5_bench.py` — Reproducible combined 4-app 200% HiDPI A/B benchmark & side-by-side screenshot harness for Pilot #5 (`bench/out/pilot5/results.json`, `compare_cad.png`, `compare_presets.png`, `compare_clipboard.png`, `snip_overlay.png`).
- `bench/ab_pilot6a_bench.py` — Reproducible 4K 200% HiDPI + private D-Bus A/B benchmark & side-by-side screenshot harness for Pilot #6A (`bench/out/pilot6a/results.json`, `compare_desktop.png`, `compare_actioncenter.png`, `compare_presets.png`).
- `bench/ab_pilot6b_bench.py` — Reproducible 4K 200% HiDPI + private D-Bus A/B benchmark & side-by-side screenshot harness for Pilot #6B (`bench/out/pilot6b/results.json`, `compare_startmenu_classic.png`, `startmenu_modern_grid.png`, `compare_taskbar_classic.png`, `compare_taskbar_modern.png`).
- `PARITY-CHECKLIST.md` — Pilot-by-pilot status, verified A/B metrics, and remaining polish items before live promotion.

## Build, Test & Benchmark

```bash
# Unit + live Xvfb (:120+) + searchd integration tests
RUSTFLAGS="-D warnings" cargo test --workspace --offline

# Optimized release build (LTO, opt-level="z", stripped)
cargo build --release --workspace --offline

# Pilot #1 A/B benchmark + 200% HiDPI side-by-side PNGs in bench/out/osd/
python3 bench/ab_bench.py

# Pilot #2 50,000-file A/B benchmark + JSON results in bench/out/search/results.json
python3 bench/ab_search_bench.py

# 100% Reversible Live Trial Swapper (never touches system packages or git repositories!)
./tools/nfua-rust-trial --status
./tools/nfua-rust-trial --dry-run wave1-safe
./tools/nfua-rust-trial --apply wave1-safe   # starter pack (11 safe apps)
./tools/nfua-rust-trial --apply all-user     # full user-space Rust desktop (excludes system-critical)
./tools/nfua-rust-trial --undo               # 1-click byte-exact restore back to Pure-Python Beta 1.3
```
