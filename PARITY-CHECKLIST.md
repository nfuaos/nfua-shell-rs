# NFUA OS Rust Lab — Parity & Promotion Checklist

Tracks every completed and in-progress pilot inside `nfua-rust-lab`, verified A/B numbers, and any remaining polish items to resolve before live promotion.

## Pilot #1 — `apps/nfua-osd-rs` (Drop-in Volume, Brightness, Media & System OSD)
- **Status:** **100% Promotion-Ready (0 remaining gaps)**
- **Reference:** `nfua-osd` (Python / Qt6)
- **Release Binary:** `target/release/nfua-osd-rs` (`2.6 MB` stripped LTO)
- **Verified A/B Benchmark (`bench/out/osd/`):**
  - Idle RSS: `63.1 MB` → **`5.9 MB`** (**10.7× lower**)
  - Idle PSS: `48.6 MB` → **`4.1 MB`** (**11.9× lower**)
  - Cold start: `344 ms` → **`37.8 ms`** (**9.1× faster**)
  - 200% HiDPI pixel parity: `~99.5%` (compact OSD) / `~98.2%` (wide MPRIS media OSD)
- **Remaining Polish Items:** None (0). All 5 parity items completed (live `zbus` MPRIS, live `pactl subscribe` while visible with RAII reap, extended CLI `nightlight`/`airplane`/`touchpad`/`screen-off`/`--get-brightness`/`brightness` sysfs+DDC/`--restart`, live `inotify` theme/fonts/geometry watch, custom icon-slot PNG resolution).

---

## Pilot #2 — `apps/nfua-searchd-rs` (Unified Search Daemon & Live `inotify` Indexer)
- **Status:** **Core + A/B Proven (3 optional polish items)**
- **Reference:** `nfua-search` (`searchd.py` + `indexer.py`, Python / SQLite)
- **Release Binary:** `target/release/nfua-searchd-rs` (`747.4 KB` stripped LTO, single process)
- **Verified 50,000-File A/B Benchmark (`bench/out/search/results.json`):**
  - Processes: `2` (`searchd.py` + `indexer.py`) → **`1`**
  - Cold start to ready socket: `609.96 ms` → **`2.61 ms`** (**233.7× faster**)
  - Full 50k initial index (+1,500 text content files): `18,672.05 ms` → **`608.47 ms`** (**30.7× faster**, `82,176 entries/s`)
  - Peak memory (`VmHWM`): `76.38 MB` → **`9.31 MB`** (**8.2× lower**)
  - Steady idle `VmRSS` / `PSS`: `68.24 / 47.77 MB` → **`9.31 / 6.83 MB`** (**7.3× / 7.0× lower**)
  - Query latency E2E (150 queries): `p50 4.278 ms / p95 7.851 ms` → **`p50 0.417 ms / p95 0.796 ms`** (**10.3× / 9.9× faster**)
  - Incremental `inotify` pickup: new file `2,011.82 ms` → **`0.24 ms`** (**8,383× faster**); new `.desktop` app `2,840.20 ms` → **`0.84 ms`** (**3,381× faster**)
- **Remaining Optional Polish Items (3):**
  1. Binary document extractors (`.pdf` via `pdftotext`, `.docx`/`.odt` zip-XML) in addition to native plain-text/code/markdown content indexing & snippets.
  2. Optional compact on-disk index snapshot cache for instant restart on 300k+ entry volumes.
  3. Dynamic loading of the full `SETTINGS-MAP.md` table at runtime (currently ships core NFUA settings built in).

---

## Pilot #3 — `apps/nfua-watchers-rs` (The 6 Headless Background Watchers)
- **Status:** **Core + A/B Proven (optional per-watcher polish items tracked below)**
- **Workspace Crate:** `apps/nfua-watchers-rs` (6 stripped LTO release binaries totaling **6.62 MB**)
- **Verified Combined 6-Watcher A/B Benchmark (`bench/out/watchers/results.json`):**
  - Combined Idle `VmRSS`: `234.06 MB` → **`20.27 MB`** (**213.79 MB saved — 11.55× lower**)
  - Combined Idle `PSS`: `111.65 MB` → **`7.88 MB`** (**103.77 MB saved — 14.17× lower**)
  - Combined Cold Start: `509.19 ms` → **`35.01 ms`** (**14.54× faster**)
  - Sidecar Subprocesses: `1` (`evtread`) → **`0`** (`7` procs → **`6`**)

| Watcher | Python RSS / PSS | Rust RSS / PSS | Python Cold | Rust Cold | Rust Binary | Remaining Polish Items |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `nfua-fmproxy-rs` (`nfua-explorer/fmproxy.py`) | 29.06 / 14.77 MB | **3.51 / 1.49 MB** | 64.49 ms | **5.95 ms** | 1.24 MB | Thunar `TrashChanged` signal relay + idle-Thunar takeover timer + Explorer auto-launch when not running |
| `nfua-powerd-rs` (`nfua-power --daemon`) | 34.18 / 17.45 MB | **3.41 / 1.44 MB** | 254.02 ms | **5.82 ms** | 1.28 MB | XInput2 ACPI button key listener + XSync idle alarms (`display_off`/`sleep_after`) + hwmon/cooling sync |
| `nfua-lockscreend-rs` (`nfua-lockscreen --daemon`) | 30.70 / 15.53 MB | **4.40 / 1.65 MB** | 31.41 ms | **5.68 ms** | 1.28 MB | X11 grab-probe verification (`xprobe`) + `ui-state.json` readiness wait + `systemd-run` locker unit launch |
| `nfua-devicesd-rs` (`nfua-devices --watch`) | 30.42 / 15.60 MB | **3.34 / 1.43 MB** | 66.75 ms | **5.70 ms** | 1.22 MB | CUPS `lpstat -e` queue check + Avahi `NameOwnerChanged` reconnect + notification `ActionInvoked` launcher |
| `nfua-steamwatch-rs` (`nfua-games --steam-watch`) | 17.95 / 9.65 MB | **2.34 / 0.50 MB** | 36.08 ms | **5.85 ms** | 0.40 MB | Native Rust VDF `localconfig.vdf` edit/shader-default pass (or invoke `nfua-games --apply-pending` hook) |
| `nfua-evtwatch-rs` (`nfua-eventviewer/watcher.py` + `evtread`) | 91.75 / 38.65 MB (2 procs) | **3.27 / 1.37 MB (1 proc)** | 56.44 ms | **6.01 ms** | 1.21 MB | Optional SNI (`StatusNotifierItem`) tray badge icon + `context_lines` journal context fetcher for inbox mode |
| **Combined 6 Watchers** | **234.06 / 111.65 MB** | **20.27 / 7.88 MB** | **509.19 ms** | **35.01 ms** | **6.62 MB** | **11.55× RSS / 14.17× PSS / 14.54× Cold Start** |

---

## Phase 0.5 — Shared Dual-Mode FreeType/Fontconfig Text & X11 MIT-SHM UI Engine (`crates/nfua-common-rs`)
- **Status:** **Complete & Verified (31 unit tests passing in `nfua-common-rs`)**
- **Modules:**
  - `crates/nfua-common-rs/src/text.rs`: Pure `dlopen("libfreetype.so.6")` + `dlopen("libfontconfig.so.1")` text engine (zero `fontdb`, zero C build deps). Resolves only the 3–5 needed NFUA font roles (`~/.config/nfua/shell/font-roles.json`), supports `TextMode::HardPixel` (`smoothing="off"`, `FT_LOAD_TARGET_MONO | FT_LOAD_MONOCHROME` + `FT_RENDER_MODE_MONO` — **0 grey halo pixels** verified by unit test) and `TextMode::Smooth` (`smoothing="on"`, `FT_LOAD_TARGET_LIGHT` + `FT_RENDER_MODE_NORMAL`, 1:1 with Qt/GTK), physical-pixel 200% HiDPI layout, hinted width/elision, Ukrainian Cyrillic (`є і ї ґ`) fallback, and a 512-entry LRU glyph cache flushed on DPI or `fonts.json` change.
  - `crates/nfua-common-rs/src/shm_surface.rs`: Reusable 24-bit TrueColor X11 MIT-SHM backbuffer (`x11rb::protocol::shm`, immediate `IPC_RMID`, chunked `PutImage` fallback, `background_pixmap=None`, `bit_gravity=NorthWest`, instant `release()` on hide), layout-independent `PhysicalKeys` (XKB group-0 keysyms for US + Ukrainian layouts), and strict HiDPI `detect_scale_strict` (`/Xft/DPI > 1000.0 => / 1024.0`, never trusting EDID mm).

---

## Pilot #4 — `apps/nfua-alttab-rs` (Drop-In Alt+Tab Switcher & Task View)
- **Status:** **Core + A/B Proven (3 optional polish items)**
- **Reference:** `nfua-alttab` (Python / Qt6 + XComposite)
- **Release Binary:** `target/release/nfua-alttab-rs` (`812.2 KB` stripped LTO, zero Qt/GTK)
- **Verified A/B Benchmark (`bench/out/alttab/results.json`, 200% HiDPI 3840×2160x24 Xvfb, 5 live 1600×960 windows, 15 open/close cycles):**
  - Cold start: `152.24 ms` → **`15.47 ms`** (**9.84× faster**)
  - Idle startup `VmRSS` / `PSS`: `69.18 / 28.38 MB` → **`9.21 / 2.49 MB`** (**7.51× / 11.40× lower**)
  - Idle `VmRSS` / `PSS` (after 15 open/close cycles + SHM release): `91.49 / 41.85 MB` → **`13.16 / 6.37 MB`** (**6.95× / 6.57× lower**, **78.33 MB RSS saved**)
  - Peak memory (`VmHWM`): `91.89 MB` → **`27.38 MB`** (**3.36× lower**)
  - Open-to-painted latency (15 cycles): Rust **`p50 8.02 ms / p95 8.26 ms`** (captures & renders all 5 live XRender thumbnails on frame 1 — zero blank placeholder flash) vs Python `p50 0.87 ms / p95 1.11 ms` (maps placeholder icons first, fills thumbnails lazily).
  - **R24 Grab-Leak Proof:** Compile-time RAII `ActiveKeyboardGrab` (`Drop` unconditionally calls `ungrab_keyboard` + `allow_events(ASYNC_KEYBOARD)`). Live Xvfb integration test destroys the active window while Alt+Tab is open, closes, and asserts an independent X11 client immediately obtains `GrabKeyboard == SUCCESS`.
  - **200% HiDPI Dual-Mode Side-by-Side Screenshots (`bench/out/alttab/`):**
    - `compare_alttab_hard.png` (`smoothing="off"` — 0 grey pixels, crisp Cyrillic `Привіт Київ — Нотатки є і ї ґ` + 5 live thumbnails)
    - `compare_alttab_smooth.png` (`smoothing="on"` — `FT_LOAD_TARGET_LIGHT` hintslight AA matching Qt 1:1)
- **Remaining Optional Polish Items (2):**
  1. Task View desktop-strip thumbnail bar (`Win+Tab` top workspace switcher strip + drag-to-desktop).
  2. Snap Assist (`snap` socket command half-screen window picker overlay).
  *(Resolved in Stage C: `.desktop` & XDG PNG+SVG `WM_CLASS` icon fallback wired via `nfua_common_rs::icon_loader::IconLoader`.)*

---

## Pilot #5 — The 4 Interactive Overlay & Utility Daemons (`cad`, `presets`, `snip`, `clipboard`)
- **Status:** **Core + A/B Proven (optional per-app polish items tracked below)**
- **Workspace Crates:** `apps/nfua-cad-rs`, `apps/nfua-presets-rs`, `apps/nfua-snip-rs`, `apps/nfua-clipboard-rs` (4 stripped LTO binaries totaling **3.42 MB / 3,499.2 KB**)
- **Verified Combined 4-App A/B Benchmark (`bench/out/pilot5/results.json`, 200% HiDPI 3840×2160x24 Xvfb):**
  - Combined Idle `VmRSS` (after full show/4K cycles + SHM release): `339.04 MB` → **`36.74 MB`** (**302.30 MB saved — 9.23× lower**)
  - Combined Idle `PSS`: `135.60 MB` → **`10.09 MB`** (**125.51 MB saved — 13.44× lower**)
  - Combined Cold Start: `497.91 ms` → **`59.89 ms`** (**8.31× faster**)
  - **200% HiDPI Visual Comparisons (`bench/out/pilot5/`):** `compare_cad.png`, `compare_presets.png`, `compare_clipboard.png`, `snip_overlay.png`

| App | Python RSS / PSS | Rust RSS / PSS | Peak HWM (Py → Rs) | Cold Start (Py → Rs) | Show / 4K Latency (Rs p50/p95) | Rust Binary | Remaining Optional Polish Items |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `nfua-cad-rs` (`nfua-cad`) | 107.11 / 44.71 MB | **9.25 / 2.56 MB** | 107.11 → **72.69 MB** | 162.35 → **15.02 ms** | 21.54 / 23.28 ms | 813.9 KB | Continuous `_NET_WM_PING` 5s hang timer + Proton/Wine prefix `Kill game` group + pick-a-window cursor mode |
| `nfua-presets-rs` (`nfua-presets`) | 76.40 / 31.40 MB | **9.38 / 2.63 MB** | 76.40 → **14.58 MB** | 122.42 → **15.01 ms** | 14.64 / 16.83 ms | 1,026.0 KB | Custom `icon_file` PNG loader + Start-button configurator handoff *(2-line narrow-blade wrap completed & verified in `pilot6a/compare_presets.png`)* |
| `nfua-snip-rs` (`snip`) | 74.69 / 30.86 MB | **9.05 / 2.43 MB** | 137.22 → **103.95 MB** | 90.84 → **14.70 ms** | `--full` 4K: **123.11 / 123.72 ms** *(vs Py 173.54 ms)*; overlay: 90.59 / 93.74 ms | 820.9 KB | Right-drag marker editor + `T` Tesseract OCR + post-capture micro-bar (`R12` grab-safe delay already baked in!) |
| `nfua-clipboard-rs` (`nfua-clipboard`) | 80.84 / 28.63 MB | **9.06 / 2.47 MB** | 80.84 → **14.89 MB** | 122.30 → **15.16 ms** | 7.20 / 9.10 ms | 838.4 KB | `net.local.Clipboard` D-Bus service + image thumbnail previews + Emoji/Symbols picker tab + restorable `cleared/` batches |
| **Combined 4 Apps** | **339.04 / 135.60 MB** | **36.74 / 10.09 MB** | **401.57 → 206.11 MB** | **497.91 → 59.89 ms** | — | **3,499.2 KB** | **9.23× RSS / 13.44× PSS / 8.31× Cold Start** |

---

## Pilot #6A — Desktop Shell & Action Center (`apps/nfua-desktop-rs` + `apps/nfua-actioncenter-rs`)
- **Status:** **Core + A/B Proven (optional per-app polish items tracked below)**
- **Workspace Crates:** `apps/nfua-desktop-rs` (**1,302.2 KB** stripped LTO, `opt-level = 3`), `apps/nfua-actioncenter-rs` (**1,577.9 KB** stripped LTO, native `zbus` `org.freedesktop.Notifications` server) — **2,880.1 KB (2.81 MB)** combined
- **Verified Combined A/B Benchmark (`bench/out/pilot6a/results.json`, 200% HiDPI 3840×2160x24 Xvfb, real 4K `nfua-midnight-silk-4k.png` wallpaper, private `dbus-daemon`):**
  - Combined Idle `VmRSS`: `257.40 MB` → **`51.16 MB`** (**206.24 MB saved on fresh Xvfb — 5.03× lower**; live desktop Python `nfua-desktop` alone runs `~634 MB`, i.e. **`~700 MB` real savings**)
  - Combined Idle `PSS`: `141.61 MB` → **`21.52 MB`** (**120.09 MB saved — 6.58× lower**)
  - Combined Cold Start: `384.94 ms` → **`146.14 ms`** (**2.63× faster**)
  - **R18 Slow Ambient Hue-Shift Wallpaper (`wallpaper_hue_shift = off | slow | medium | fast`):**
    - Luminance-preserving 3×3 Rodrigues RGB Q14 rotation over ONLY the non-black bounding box (`bbox = 86.8%` on 4K Midnight Silk = 7.2M pixels), 4-band `std::thread::scope` parallelization, auto-pauses to `0.00%` CPU when covered by a fullscreen/maximized window or locked (`LockWatch`).
    - Verified 4K hue-shift frame time: **`p50 = 5.75 ms` / `p95 = 5.86 ms`** (nearly 3× faster than the `< 15 ms` target!).
  - **200% HiDPI Visual Comparisons (`bench/out/pilot6a/`):**
    - `compare_desktop.png`: 4K Midnight Silk wallpaper + shadowed dual-mode FreeType Desktop icon grid (This PC, Home, Recycle Bin, folders, Ukrainian `Нотатки є і ї ґ.txt`).
    - `compare_actioncenter.png`: Dark right-edge Action Center panel with 5 live D-Bus notifications (including Ukrainian `Привіт Київ — Оновлення завершено` and critical red-accent stripe), `Clear all`, `Collapse`, 4-column quick-action tiles, and brightness slider.
    - `compare_presets.png`: Updated 3-slice Split Arc Blades wheel verifying clean 2-line `"2 | Max / smoothness"` wrap (zero ellipsizing).

| App | Python RSS / PSS | Rust RSS / PSS | Peak HWM (Py → Rs) | Cold Start (Py → Rs) | Key Latency Metric (Rs) | Rust Binary | Remaining Optional Polish Items |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `nfua-desktop-rs` (`nfua-desktop`) | 145.06 / 82.01 MB *(634 MB live)* | **40.98 / 18.31 MB** | 176.17 → **41.34 MB** | 213.55 → **131.28 ms** | R18 4K hue: **5.54 ms**; Aurora 4K: **3.19 ms**; Starfield 4K: **1.62 ms** *(auto-pause 0.00% CPU!)* | 1,302.2 KB | Drag-and-drop & Explorer file-ops bridge + Personalize dialog + timed slideshow + inline `F2` rename *(Live Wallpapers Phase 2 + real PNG/SVG `IconLoader` + shared RAII right-click `context_menu` completed in Stages B, C & 8B!)* |
| `nfua-actioncenter-rs` (`nfua-actioncenter`) | 112.34 / 59.60 MB | **10.18 / 3.21 MB** *(11.71 / 3.80 MB polished)* | 112.34 → **22.69 MB** | 171.39 → **14.86 ms** | D-Bus `Notify`: **3.33 ms** *(vs Py 7.36 ms)*; Panel open: **9.11 / 12.07 ms** | 1,577.9 KB | MPRIS Now Playing card + per-app PulseAudio volume mixer + Home Assistant climate line + stacked multi-card groups *(Top `Keep awake ▾` pill, Master Volume bar, crisp 1px card borders, and all 12 drawn vector quick-tile icons completed & verified in `polish/compare_actioncenter_polished.png`!)* |
| **Combined Pilot #6A** | **257.40 / 141.61 MB** | **51.16 / 21.52 MB** | **288.51 → 64.03 MB** | **384.94 → 146.14 ms** | — | **2,880.1 KB** | **5.03× RSS / 6.58× PSS / 2.63× Cold Start** |

---

## Pilot #6B — The Crown Jewels: Start Menu & Taskbar (`apps/nfua-startmenu-rs` + `apps/nfua-taskbar-rs`)
- **Status:** **Core + A/B Proven (optional per-app polish items tracked below)**
- **Workspace Crates:** `apps/nfua-startmenu-rs` (**1,167.6 KB** stripped LTO), `apps/nfua-taskbar-rs` (**1,134.6 KB** stripped LTO) — **2,302.2 KB (2.25 MB)** combined
- **Design Rule Locked:** Strict **90-degree sharp corners** on every NFUA 3×3 square-grid logo/emblem (Start button `1:4:1` whole-pixel grid + `NFUA OS Links` 3×3 emblem; zero rounding, zero squircle wrapper).
- **Verified Combined A/B Benchmark (`bench/out/pilot6b/results.json`, 200% HiDPI 3840×2160x24 Xvfb + private `dbus-daemon`):**
  - Combined Idle `VmRSS`: `244.27 MB` *(~399 MB live)* → **`20.51 MB`** (**223.76 MB saved on fresh Xvfb — 11.91× lower**)
  - Combined Idle `PSS`: `110.11 MB` → **`6.22 MB`** (**103.89 MB saved — 17.70× lower!**)
  - Combined Cold Start: `714.52 ms` → **`31.18 ms`** (**22.92× faster!**)
  - **R13 Search-Box Zero-Gap Proof:** Python GTK3 showed **`556 px`** empty gap in left-aligned search-box mode; Rust `nfua-taskbar-rs` guarantees **`0 px`** (`search.x == start.x + start.w`, verified by unit test, live Xvfb integration test, and `compare_taskbar_classic.png`!).
  - **R17 Zero-Delay App & Icon Reload (`nfua-startmenu-rs`):** Pure-`libc` `inotify` watching XDG `applications` + `icons/hicolor` while hidden — newly installed `.desktop` apps + PNG icons appear on the very first open (verified by integration test!).
  - **R25 "Taskbar Wall" (`nfua-taskbar-rs`):** Retains withdrawn/stuck game & app windows with an amber indicator (`#f59e0b`) while `/proc/<pid>` is still alive, clearing automatically once the PID exits (verified by live Xvfb integration test!).
  - **R35 + R36 Start Menu Layouts (`nfua-startmenu-rs`):** Dual layouts (`layout = classic | modern`), size presets (`compact | normal | large`, icons never cramped `18px`), `show_recent = false` expanded full-grid mode, and `NFUA OS Links` pinned at the bottom above `Back` with 6 colourful non-monochrome icons.
  - **200% HiDPI Visual Comparisons (`bench/out/pilot6b/`):**
    - `compare_startmenu_classic.png` (Python vs Rust Classic 2-Column)
    - `startmenu_modern_grid.png` (Rust Modern Centered Grid showcase)
    - `compare_taskbar_classic.png` (Python vs Rust Classic + Search Box — proving 0 px R13 gap!)
    - `compare_taskbar_modern.png` (Python vs Rust Modern Centered)

| App | Python RSS / PSS | Rust RSS / PSS | Peak HWM (Py → Rs) | Cold Start (Py → Rs) | Key Latency Metric (Rs) | Rust Binary | Remaining Optional Polish Items |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `nfua-startmenu-rs` (`nfua-startmenu`) | 110.43 / 54.25 MB *(262 MB live)* | **9.49 / 2.67 MB** *(11.59 / 3.53 MB w/ real icons)* | 110.43 → **15.71 MB** | 262.18 → **14.63 ms** | Open-to-painted: **1.69 / 3.47 ms** (p50/p95) | 1,167.6 KB | Drag-and-drop pin insertion mark + Recent Items / Control Panel hover submenus + jump lists + themed power confirmation dialog *(Real PNG/SVG `IconLoader` + drawn vector footer icons + shared RAII right-click `context_menu` completed in Stages C & 8B!)* |
| `nfua-taskbar-rs` (`nfua-taskbar`) | 133.84 / 55.86 MB | **11.02 / 3.55 MB** *(11.96 / 3.70 MB w/ real icons)* | 133.84 → **11.02 MB** | 452.35 → **16.55 ms** | EWMH redraw: **1.05 / 1.05 ms** (p50/p95); R13 gap: **0 px** | 1,134.6 KB | Hover window preview cards + SNI/XEmbed live tray icons + Calendar / Network / Volume / Battery flyouts + vertical left/right edge layout & drag-to-reorder *(Real PNG/SVG `IconLoader` + `DD.MM.YYYY` locale date + strict 90° 3×3 logo + Win+X & right-click `context_menu` w/ R25 Force Close completed in Stages C & 8B!)* |
| **Combined Pilot #6B** | **244.27 / 110.11 MB** | **20.51 / 6.22 MB** | **244.27 → 26.73 MB** | **714.52 → 31.18 ms** | — | **2,302.2 KB** | **11.91× RSS / 17.70× PSS / 22.92× Cold Start** |

---

## Pilot #7 — Always-On Task Manager & On-Demand Photo Viewer (`apps/nfua-taskmgr-rs` + `apps/nfua-photoviewer-rs`)
- **Status:** **Core + A/B Proven (Stage A Verified & Committed)**
- **Workspace Crates:** `apps/nfua-taskmgr-rs` (**980.6 KB** stripped LTO, `opt-level = 3`), `apps/nfua-photoviewer-rs` (**2,279.9 KB** stripped LTO, `opt-level = 3`, `resvg` `default-features = false` zero `fontdb` bloat)
- **Verified A/B Benchmark (`bench/out/pilot7/results.json`, 200% HiDPI 3840×2160x24 Xvfb):**
  - **`nfua-taskmgr-rs` (vs C++/Qt6 `nfua-taskmgr`):**
    - Hidden tray startup `VmRSS` / `PSS`: `41.81 / 19.63 MB` → **`3.42 / 1.10 MB`** (**12.23× RSS / 17.85× PSS lower — hits the ~4–5 MB user target!**)
    - Post-show/hide idle `VmRSS` / `PSS` (after full SHM drop + `malloc_trim(0)`): `60.65 / 22.46 MB` → **`9.35 / 2.42 MB`** (**6.49× RSS / 9.28× PSS lower**)
    - Cold start: `135.75 ms` → **`13.07 ms`** (**10.39× faster**)
    - Open-to-painted latency: **`p50 = 7.25 ms` / `p95 = 7.90 ms`**
    - Features: 1 Hz rolling 60-second ring buffers (CPU/per-core, RAM/Swap, Disk, Network, GPU sysfs), Processes / Performance / Startup / Details tabs, `nfua_common_rs::protected` kill guard, `--hidden`/`--show`/`--restart`/`--status`.
  - **`nfua-photoviewer-rs` (vs Python/Qt6 `nfua-photoviewer`):**
    - Idle memory (on-demand architecture): `~178 MB` live resident Python → **`0.00 MB` idle** (**∞ reduction — zero background RAM!**)
    - Active 4K PNG `VmRSS` / `PSS`: `142.32 / 81.81 MB` → **`51.77 / 40.02 MB`** (**2.75× RSS / 2.04× PSS lower**)
    - Peak `VmHWM` on 4K PNG: `154.05 MB` → **`88.36 MB`**
    - 4K cold open-to-first-frame: `449.25 ms` → **`186.68 ms`** (**2.41× faster**, decode `123.23 ms`)
    - Formats: PNG, JPEG + EXIF orientation, WebP, GIF, BMP, ICO, SVG (`resvg` zero-`fontdb`), zoom/pan/rotate/fullscreen (`FS`)/EXIF sidebar.
  - **200% HiDPI Visual Comparisons (`bench/out/pilot7/`):** `compare_taskmgr.png`, `compare_photoviewer.png`

---

## Stage B — NFUA Live Wallpapers Phase 2 (Inside `apps/nfua-desktop-rs`)
- **Status:** **Complete, Benchmarked & Verified (`bench/out/live_wallpapers/`)**
- **Config Keys:** `wallpaper.live = "off" | "hue-shift" | "aurora-silk" | "starfield" | "video:/path/to/loop.mp4|.webm|.mkv"`, `wallpaper.live_fps` (`1..60`, default `20`), `wallpaper.pause_on_battery` (bool).
- **Verified 4K Live Benchmarks (`bench/out/live_wallpapers/results.json`):**
  - **Aurora Silk 4K (`3840×2160`):** **`p50 = 3.19 ms` / `p95 = 3.29 ms`** (Q12 1024-entry sine LUT + 8-band `std::thread::scope`)
  - **Starfield 4K (`3840×2160`):** **`p50 = 1.62 ms` / `p95 = 2.32 ms`** (320-star 3-layer parallax drift)
  - **Polyhedra 4K (`3840×2160`):** **`≈ 1.4–1.8 ms` / incremental frame** (release, 16 cores; `polyhedra_preview` ignored test). Morphing octahedron → stella octangula → cuboctahedron → icosahedron → small stellated dodecahedron → great dodecahedron → great stellated dodecahedron → dodecahedron; exact face planes unit-tested; fixed ≈ 19 % dirty square with a `1/z` z-buffer; incremental frames pixel-identical to full ones.
  - **R18 Hue-Shift 4K (`3840×2160`):** **`p50 = 5.54 ms` / `p95 = 5.65 ms`**
  - **Strict `0.00%` CPU Auto-Pause Proof:** Active 20 FPS Aurora (`27.5%` across 8 threads, `42.52 MB` RSS / `19.31 MB` PSS) drops to **`0.00%` CPU** with **`0` frames ticked** the instant a fullscreen/maximized window covers the desktop (or on battery / LockWatch), resuming cleanly in **`19.83 ms`**!
  - **Hardware Video Wallpapers (`mpv --wid=<xid>`):** `MpvWallpaperGuard` with JSON IPC `set_property pause` + `SIGSTOP`/`SIGCONT` fallback + compile-time leak-proof RAII `Drop` (zero orphaned `mpv` processes) + graceful fallback to static wallpaper when file/binary is missing.
  - **4K 3-Panel Showcase:** `bench/out/live_wallpapers/live_wallpapers_showcase.png`

---

## Stage C — Shared PNG/SVG Icon Loader & Visual Polish Pass
- **Status:** **Complete & Visually Verified (`bench/out/polish/`)**
- **Shared Engine (`crates/nfua-common-rs/src/icon_loader.rs`):** Fast cached `IconLoader` resolving explicit paths, `icons.json` slots, `.desktop` `Icon=` entries, XDG icon themes (`hicolor`, `elementary-xfce-dark`, `Adwaita`, `Papirus`, `breeze`, `Tango`, `/usr/share/pixmaps`), smart NFUA/freedesktop aliases, bilinear premultiplied PNG scaling, and pure-Rust SVG rasterization (`resvg` with `default-features = false`, zero `fontdb` bloat!).
- **Wired & Verified Across 5 UI Daemons:**
  - `nfua-taskbar-rs`: Real NFUA/system PNG+SVG icons + locale `DD.MM.YYYY` clock date + strict 90° 3×3 Start logo + `0 px` R13 gap (`bench/out/polish/compare_taskbar_polished.png`).
  - `nfua-startmenu-rs`: Real PNG+SVG icons across Classic & Modern Grid + crisp drawn vector **Folder**, **Settings Gear**, and **Power** footer buttons (`bench/out/polish/compare_startmenu_polished.png`, `startmenu_modern_polished.png`).
  - `nfua-actioncenter-rs`: Top **`Keep awake ▾`** pill + **Master Volume** bar + crisp 1px card borders + chat bubble icons + **all 12 crisp drawn vector quick-action tile icons** + drawn Sun brightness icon (`bench/out/polish/compare_actioncenter_polished.png`).
  - `nfua-desktop-rs`: Real PNG/SVG icons for This PC, Home, Recycle Bin, folders, files, and `.desktop` launchers.
  - `nfua-alttab-rs`: `WM_CLASS` → `IconLoader` PNG/SVG fallback when windows omit `_NET_WM_ICON`.

---

---

## Stage 8A — The Last 5 Always-On Background Daemons (`project`, `search-ui`, `polkit-agent`, `network-agent`, `phonelink`)
- **Status:** **Core + A/B Proven (Committed & Visually Verified)**
- **Workspace Crates:** `apps/nfua-project-rs` (**1,034.4 KB**), `apps/nfua-search-ui-rs` (**1,577.8 KB**), `apps/nfua-polkit-agent-rs` (**1,755.9 KB**), `apps/nfua-network-agent-rs` (**1,768.3 KB**), `apps/nfua-phonelink-rs` (**1,238.3 KB**) — **7.20 MB (7,374.7 KB)** combined
- **Verified Combined A/B Benchmark (`bench/out/pilot8a/results.json`, 200% HiDPI 4K Xvfb + isolated `dbus-daemon`):**
  - Combined Idle `VmRSS`: `527.00 MB` → **`19.03 MB`** startup (`46.82 MB` post-hide after full SHM drop + `malloc_trim(0)`) — **27.69× smaller startup!**
  - Combined Idle `PSS`: **`7.66 MB`** startup (`14.04 MB` post-hide)
  - **200% HiDPI Visual Comparisons (`bench/out/pilot8a/`):** `compare_project.png`, `compare_search_ui.png`, `polkit_network_modals.png`

| Daemon | Reference Live RSS | Rust Startup RSS / PSS | Rust Post-Hide RSS / PSS | Cold / Key Latency | Rust Binary | Notes |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `nfua-project-rs` (`nfua-settings --project --resident`) | 170.00 MB | **3.43 / 1.10 MB** | 10.38 / 2.69 MB | 22.89 ms / open **19.43 ms** | 1,034.4 KB | Native Win+P right-edge flyout, `x11rb` RandR outputs, crisp two-monitor vector schematics |
| `nfua-search-ui-rs` (`nfua-search` Win+S UI) | 176.00 MB | **3.84 / 1.51 MB** | 10.79 / 3.09 MB | 42.53 ms / query **0.01 ms** | 1,577.8 KB | Direct `searchd` Unix socket client, real `IconLoader` PNG+SVG icons, built-in math calc |
| `nfua-polkit-agent-rs` (Polkit auth agent) | 60.00 MB | **4.21 / 1.84 MB** | 11.18 / 3.49 MB | 43.13 ms | 1,755.9 KB | Native `zbus` `org.freedesktop.PolicyKit1.AuthenticationAgent`, masked password modal, RAII grab |
| `nfua-network-agent-rs` (NM secret agent) | 61.00 MB | **4.22 / 1.85 MB** | 11.14 / 3.41 MB | 44.24 ms | 1,768.3 KB | Native `zbus` `org.freedesktop.NetworkManager.SecretAgent`, Wi-Fi/VPN passphrase modal |
| `nfua-phonelink-rs` (Phone Link daemon) | 60.00 MB | **3.33 / 1.36 MB** | 3.33 / 1.36 MB | 10.14 ms | 1,238.3 KB | Native `zbus` `io.github.nfuaos.PhoneLink` + loopback TCP pairing/clipboard/notify daemon |
| **Combined Stage 8A (5 Daemons)** | **527.00 MB** | **19.03 / 7.66 MB** | **46.82 / 14.04 MB** | — | **7,374.7 KB** | **27.69× Startup RSS Reduction (-507.97 MB)** |

---

## Stage 8B — Shared RAII Context Menus & Native File Explorer (`context_menu.rs` + `apps/nfua-explorer-rs`)
- **Status:** **Core + A/B Proven (Committed & Visually Verified)**
- **Shared Widget (`crates/nfua-common-rs/src/context_menu.rs`):** Native X11 override-redirect popup menu (`< 1 ms` open, drops SHM on close, Dark/Light theme, 200% HiDPI FreeType, hover highlight, icons, separators, check/radio marks, nested `▸` submenus, keyboard navigation, click-outside dismiss, compile-time leak-proof RAII `KeyboardGrabGuard` + `PointerGrabGuard` verified by live Xvfb grab-release test). Wired into **Desktop**, **Taskbar (Win+X Power Menu + empty + app/R25 Force Close)**, **Start Menu**, and **Explorer**.
- **File Explorer (`apps/nfua-explorer-rs`, `2,185.4 KB`, `opt-level = 3`):**
  - Verified A/B Benchmark (`bench/out/pilot8b/results.json`):
    - On-demand idle: **`0.00 MB`** (vs live Python `163.00 MB` RSS / `78.00 MB` PSS); cold open+shot **`50.47 ms`**
    - Optional `--daemon` idle: **`4.16 MB` startup RSS / `1.80 MB` PSS** (`11.41 / 3.37 MB` post-hide)
    - **10,000-file directory load:** **`10.79 ms`** (`36.59 ms` E2E full 200% HiDPI paint vs Python scandir `16.62 ms`); active 10k RAM **`26.09 MB` RSS / `18.34 MB` PSS** (**6.25× RSS / 4.25× PSS smaller!**)
  - Features: Multi-tab bar, Quick Access, live This PC `/proc/mounts` + `statvfs` drive usage bars, Details + Large Icons views, `Trash` (`~/.local/share/Trash`), 1-click **Allow & Run** for `.AppImage`, Properties modal, threaded Copy/Move progress overlay, `inotify` auto-refresh, full right-click context menus.
  - **200% HiDPI Visual Comparisons (`bench/out/pilot8b/`):** `compare_explorer.png`, `context_menus_showcase.png`

---

## Stage 9 — Native Settings + Iconic Classic Control Panel > System (`apps/nfua-settings-rs`)
- **Status:** **Core + A/B Proven (Committed & Visually Verified)**
- **Release Binary:** `target/release/nfua-settings-rs` (**2,029.3 KB**, `opt-level = 3`)
- **Verified A/B Benchmark (`bench/out/pilot9/results.json`, 200% HiDPI 4K Xvfb):**
  - Idle RAM: **`0.00 MB`** (on-demand)
  - Active RAM: `148.00 MB` RSS / `74.00 MB` PSS (Python) → **`25.96 MB` RSS / `11.22 MB` PSS** (**5.70× RSS / 6.60× PSS smaller!**)
  - Cold open to first frame: **`34.26 ms`**
  - **Update & Security Native Rust Parse (zero-copy `mmap` + 8-way parallel `libc::memchr`):** **`11.11 ms` p50** across all `2,568` installed dpkg packages + 150 MB `/var/lib/apt/lists/*_Packages` + `/var/log/apt/history.log` (`80` pending updates detected) vs `apt list --upgradable` **`747.69 ms`** (**67.3× faster!**)
  - Features: All 12 Settings pages (Home, System, Devices, Network, Personalisation w/ Live Wallpapers Phase 2 controls, Apps, Accounts, Time & Language, Gaming, Accessibility, Privacy, Update & Security, About w/ strict 90° 3×3 NFUA emblem) + **Iconic Classic Control Panel > System (`--classic-system` / `--control-panel`)** with **NFUA Performance Index ELO Card** (exact 7 tiers & percentile curve) and strict 90° 3×3 NFUA logo + `NFUA OS` wordmark.
  - **200% HiDPI Visual Comparisons (`bench/out/pilot9/`):** `compare_settings_home.png`, `compare_settings_update.png`, `settings_personalisation_live_wp.png`, `settings_about.png`, `compare_classic_system.png`

---

## Stage 10 — Native Pure-Rust Terminal Emulator (`apps/nfua-terminal-rs`)
- **Status:** **Core + A/B Proven (Verified & Visually Inspected)**
- **Release Binary:** `target/release/nfua-terminal-rs` (**1,984.3 KB**, `opt-level = 3`, zero GTK / zero VTE)
- **Verified A/B Benchmark (`bench/out/pilot10/results.json`, 200% HiDPI 4K Xvfb):**
  - Idle RAM: **`0.00 MB`** (on-demand)
  - Active RAM (200% HiDPI): Python GTK3/VTE `nfua-terminal` `124.25 MB` RSS / `44.31 MB` PSS (C GTK3 `xfce4-terminal` `43.97 / 13.12 MB`) → **`19.80 MB` RSS / `7.59 MB` PSS** (**6.28× smaller RSS / 5.84× smaller PSS vs `nfua-terminal`, and 2.22× smaller than `xfce4-terminal`!**)
  - Cold open to first mapped frame: **`19.94 ms`** (Dark)
  - Full-screen 200% HiDPI redraw: **`1.17 ms`** (Dark) / **`1.55 ms`** (Light) (**under `< 2 ms` target!**)
  - Real live PTY `seq 1 100000` + VT100/UTF-8 parsing + 10,000-line scrollback: **`65.31 ms` p50** (`last_line = "100000"`)
  - Features: Pure `libc::openpty` + `fork`/`execvp` + `TIOCSWINSZ`, multi-tab bar (`Ctrl+Shift+T`/`W`, `Ctrl+Tab`, `+`), VT100/ANSI/xterm-256color/24-bit TrueColor, alternate screen buffer (`?1049h/l` for `vim`/`htop`/`less`), UTF-8 + full Ukrainian Cyrillic (`є і ї ґ`), dual-mode FreeType `Noto Mono`, 10,000-line scrollback, mouse selection & shared `context_menu`, **R26 local `~/.bash_history` & `$PATH` subtle inline ghost-text autocomplete** (Right/End accepts, automatically suppressed when PTY `ECHO` is off for passwords!), and full CLI contract (`--cwd`/`--working-directory`, `-e`/`--`, `--status`/`--get`/`--set`/`--keys`/`--quit`).
  - **200% HiDPI Dark + Light Showcase (`bench/out/pilot10/`):** `compare_terminal.png`

---

## Pilot #11 — Reflex & Portal Pack (`filedialog`, `run`, `notepad`, `calc`) + Iconic Cyan+Gold 3×3 Logo
- **Status:** **Complete, Benchmarked & Visually Verified (`bench/out/pilot11/`)**
- **Canonical Logo Update:** Added `ShmSurface::draw_nfua_logo_3x3` in `nfua-common-rs` (strict 90° sharp corners: 8 cyan `#38bdf8` outer squares + 1 gold `#ffd700` center square) and updated `nfua-settings-rs` Sidebar, About, and `--classic-system` (`#38bdf8` `NFUA OS` wordmark).
- **Verified Benchmark (`bench/out/pilot11/results.json`, 200% HiDPI 4K Xvfb + isolated private `dbus-daemon`):**
  - `nfua-filedialog-rs` (`2,247.8 KB`): Native `zbus` `org.freedesktop.impl.portal.FileChooser` (`OpenFile`/`SaveFile` proven on private bus) + CLI `--open`/`--save`/`--folder`, real `IconLoader` icons, **`0.00 MB` idle**, **`18.43 MB` active RSS / `7.12 MB` PSS**.
  - `nfua-run-rs` (`760.5 KB`): Classic `Win+R` Run dialog w/ history dropdown, `$PATH` autocomplete, polkit checkbox, cyan+gold 3×3 logo, **`0.00 MB` idle**, **`11.75 MB` active RSS / `3.32 MB` PSS**.
  - `nfua-notepad-rs` (`732.9 KB`): Multi-tab, UTF-8 + Ukrainian Cyrillic, Find/Replace (`Ctrl+F`/`Ctrl+H`), undo/redo, word wrap, `Noto Mono`, **`0.00 MB` idle**, **`17.66 MB` active RSS / `6.23 MB` PSS**.
  - `nfua-calc-rs` (`727.1 KB`): Standard + Scientific + Programmer (`HEX`/`DEC`/`OCT`/`BIN`) modes + History tape, **`0.00 MB` idle**, **`14.25 MB` active RSS / `4.57 MB` PSS**.
  - **200% HiDPI Screenshots (`bench/out/pilot11/`):** `compare_filedialog.png`, `pilot11_reflex_pack.png`

---

## Pilot #12 — Gaming Flagship Pack (`overlay`, `gamemode`, `games`)
- **Status:** **Complete, Benchmarked & Visually Verified (`bench/out/pilot12/`)**
- **Verified Benchmark (`bench/out/pilot12/results.json`, 200% HiDPI 4K Xvfb):**
  - `nfua-overlay-rs` (`727.9 KB`): Zero-overhead `Alt+Z` gaming overlay daemon — **`2.56 MB` hidden startup RSS / `0.71 MB` PSS** (`10.12 / 2.40 MB` post-hide after SHM drop + `malloc_trim(0)`), live hwmon/proc telemetry, cyan+gold 3×3 logo, Record / Instant Replay / Screenshot / Game Mode / Perf Preset tiles.
  - `nfua-gamemode-rs` (`426.0 KB`): **`0.00 MB` idle**, **`1.13 ms`** toggle latency (`--on`/`--off`/`--toggle`/`--status`), isolated/simulated safe in tests.
  - `nfua-games-rs` (`1,268.9 KB`): **`0.00 MB` idle**, **`23.27 MB` active RSS / `10.27 MB` PSS**, natively parses real Steam `libraryfolders.vdf`/`appmanifest_*.acf` + Heroic + Lutris + real Steam header cover art, Installed/All/Favourites tabs, **`R22` "What to play?" random picker honoring "Include not installed"**, and **`R23` 1-click Apply & Play banner**.
  - **200% HiDPI Screenshots (`bench/out/pilot12/`):** `pilot12_overlay.png`, `pilot12_games_library.png`

---

## Pilot #13 — App Store & Boot-to-Login Pack (`install`, `greeter`)
- **Status:** **Complete, Benchmarked & Visually Verified (`bench/out/pilot13/`)**
- **Verified Benchmark (`bench/out/pilot13/results.json`, 200% HiDPI 4K Xvfb):**
  - `nfua-install-rs` (`1,501.1 KB`): **`0.00 MB` idle**, **`23.05 MB` active RSS / `9.63 MB` PSS**, zero-copy `libc::mmap` dpkg status scanner (**`2,568` installed packages in `1.35 ms`!**) + direct Flatpak dir scan, Craft Early Alpha / Gaming / Browsers / Essentials catalog, real PNG/SVG icons, live `✓ Installed` badges, non-destructive `--dry-run`.
  - `nfua-greeter-rs` (`1,241.4 KB`): **`0.00 MB` idle** (login-time only), **`24.79 MB` active RSS / `10.02 MB` PSS**, **`36.27 ms`** open, blurred/dimmed wallpaper scrim, crisp clock/date, strict 90° cyan+gold 3×3 emblem + `#38bdf8` `NFUA OS` wordmark, avatar + masked password box + Session/Layout/Accessibility/Power bar (tested strictly in standalone `--test-mode` on hidden Xvfb).
  - **200% HiDPI Screenshots (`bench/out/pilot13/`):** `pilot13_app_installer.png`, `pilot13_greeter.png`

---

## Pilot #14 — Creative & Desk Pack (`paint`, `clock`, `sticky`, `sound`)
- **Status:** **Complete, Benchmarked & Visually Verified (`bench/out/pilot14/`)**
- **Verified Benchmark (`bench/out/pilot14/results.json`, 200% HiDPI 4K Xvfb, `NFUA_SOUND_MOCK=1`):**
  - `nfua-paint-rs` (`1,340.7 KB`): **`0.00 MB` idle**, **`21.39 MB` active RSS / `8.86 MB` PSS**, Pencil / Brush / Eraser / Flood Fill (BFS) / Line / Rect / Ellipse / Colour Picker / Text, 20-colour palette, zoom, undo/redo, PNG/JPEG load & save.
  - `nfua-clock-rs` (`718.6 KB`): **`0.00 MB` idle**, **`13.62 MB` active RSS / `4.17 MB` PSS**, Pomodoro Focus, Timer, Stopwatch w/ Laps, World Clock, Alarms.
  - `nfua-sticky-rs` (`720.9 KB`): **`0.00 MB` idle**, **`13.04 MB` active RSS / `3.92 MB` PSS**, coloured cards, checklists, Cyrillic, atomic JSON auto-save.
  - `nfua-sound-rs` (`766.6 KB`): **`0.00 MB` idle**, **`13.98 MB` active RSS / `4.38 MB` PSS**, `mmsys.cpl` Playback / Recording / Sounds / Comms tabs, mock-safe PipeWire/PulseAudio sink & source listing + dB volume meter bars.
  - **200% HiDPI Screenshots (`bench/out/pilot14/`):** `pilot14_paint.png`, `pilot14_clock_sticky_sound.png`

---

## COMPLETE 36-CRATE / 40-BINARY FULL-OS RUST LAB SCOREBOARD

### Part A — All 24 Always-On Resident Daemons *(was 26 processes)*

| Pilot / Stage | Daemons | Reference Idle `VmRSS` | Rust Idle `VmRSS` | Reference Idle `PSS` | Rust Idle `PSS` | Reduction (RSS / PSS) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Pilot #1 (`nfua-osd-rs`) | 1 | 63.10 MB | **5.90 MB** | 48.60 MB | **4.10 MB** | 10.69× / 11.85× |
| Pilot #2 (`nfua-searchd-rs`) | 1 *(was 2)* | 68.24 MB | **9.31 MB** | 47.77 MB | **6.83 MB** | 7.33× / 6.99× |
| Pilot #3 (`nfua-watchers-rs`) | 6 *(was 7)* | 234.06 MB | **20.27 MB** | 111.65 MB | **7.88 MB** | 11.55× / 14.17× |
| Pilot #4 (`nfua-alttab-rs`) | 1 | 91.49 MB | **13.16 MB** | 41.85 MB | **6.37 MB** | 6.95× / 6.57× |
| Pilot #5 (`cad`/`presets`/`snip`/`clipboard`) | 4 | 339.04 MB | **36.74 MB** | 135.60 MB | **10.09 MB** | 9.23× / 13.44× |
| Pilot #6A (`desktop`/`actioncenter`) | 2 | 257.40 MB *(~746 MB live)* | **51.16 MB** | 141.61 MB | **21.52 MB** | 5.03× / 6.58× |
| Pilot #6B (`startmenu`/`taskbar`) | 2 | 244.27 MB *(~399 MB live)* | **20.51 MB** | 110.11 MB | **6.22 MB** | 11.91× / 17.70× |
| Pilot #7A (`nfua-taskmgr-rs` hidden tray) | 1 | 41.81 MB *(60.65 MB post-show)* | **3.42 MB** *(9.35 MB post-show)* | 19.63 MB *(22.46 MB)* | **1.10 MB** *(2.42 MB)* | **12.23× / 17.85×** |
| Stage 8A (`project`/`search-ui`/`polkit`/`net`/`phonelink`) | 5 | 527.00 MB | **19.03 MB** *(46.82 MB post-hide)* | ~260.00 MB est. | **7.66 MB** *(14.04 MB post-hide)* | **27.69× startup RSS** |
| Pilot #12 (`nfua-overlay-rs` hidden Alt+Z HUD) | 1 | ~65.00 MB | **2.56 MB** *(10.12 MB post-hide)* | ~30.00 MB est. | **0.71 MB** *(2.40 MB post-hide)* | **25.39× startup RSS** |
| **Grand Total — All 24 Always-On Resident Daemons** | **24** *(was 26 procs)* | **~1,931.41 MB** *(~2,575 MB live!)* | **182.06 MB** *(223.34 MB post-hide)* | **~946.82 MB** | **72.48 MB** *(81.87 MB post-hide)* | **10.6× (14.1× live!) RSS / ~13.1× PSS (-1.75 GB to -2.39 GB saved!)** |

### Part B — All 16 Zero-Idle On-Demand Everyday & Core Apps (`0.00 MB` Idle Each!)

| Pilot / Stage | Binary | Size | Idle RAM | Active RSS / PSS (200% HiDPI) | Key Verified Highlight |
| --- | --- | ---: | ---: | ---: | --- |
| Pilot #7B | `nfua-photoviewer-rs` | 2,279.9 KB | **0.00 MB** | **51.77 / 40.02 MB** *(4K PNG)* | 4K open 186.7 ms; PNG/JPG/WebP/GIF/BMP/ICO/SVG |
| Stage 8B | `nfua-explorer-rs` | 2,185.4 KB | **0.00 MB** | **26.09 / 18.34 MB** *(10k dir)* | 10,000-file dir in **10.79 ms**; opt. 4.16 MB `--daemon` |
| Stage 9 | `nfua-settings-rs` | 2,029.3 KB | **0.00 MB** | **25.68 / 11.22 MB** | Native Update scan **11.11 ms** (**67.3×** vs `apt`) + Classic System |
| Stage 10 | `nfua-terminal-rs` | 1,984.3 KB | **0.00 MB** | **19.80 / 7.59 MB** | **1.17 ms** 200% redraw, **65.3 ms** `seq 100k`, 6.28× vs Py VTE |
| Pilot #11 | `nfua-filedialog-rs` | 2,247.8 KB | **0.00 MB** | **18.43 / 7.12 MB** | Native `zbus` `xdg-desktop-portal` FileChooser + CLI |
| Pilot #11 | `nfua-run-rs` | 760.5 KB | **0.00 MB** | **11.75 / 3.32 MB** | Classic `Win+R`, history dropdown, PATH autocomplete |
| Pilot #11 | `nfua-notepad-rs` | 732.9 KB | **0.00 MB** | **17.66 / 6.23 MB** | Multi-tab, Cyrillic, Find/Replace, undo/redo, `Noto Mono` |
| Pilot #11 | `nfua-calc-rs` | 727.1 KB | **0.00 MB** | **14.25 / 4.57 MB** | Standard / Scientific / Programmer + History tape |
| Pilot #12 | `nfua-gamemode-rs` | 426.0 KB | **0.00 MB** | CLI (`1.13 ms` toggle) | CPU governor / compositor pause / DND controller |
| Pilot #12 | `nfua-games-rs` | 1,268.9 KB | **0.00 MB** | **23.27 / 10.27 MB** | Native Steam VDF/ACF + Heroic + Lutris + R22 + R23 |
| Pilot #13 | `nfua-install-rs` | 1,501.1 KB | **0.00 MB** | **23.05 / 9.63 MB** | Zero-copy `mmap` 2,568 dpkg pkgs in **1.35 ms** + Flatpak |
| Pilot #13 | `nfua-greeter-rs` | 1,241.4 KB | **0.00 MB** | **24.79 / 10.02 MB** | Native LightDM greeter, blurred wallpaper, cyan+gold 3×3 |
| Pilot #14 | `nfua-paint-rs` | 1,340.7 KB | **0.00 MB** | **21.39 / 8.86 MB** | 9 raster tools, BFS flood fill, 20 colours, undo/redo, PNG/JPG |
| Pilot #14 | `nfua-clock-rs` | 718.6 KB | **0.00 MB** | **13.62 / 4.17 MB** | Pomodoro Focus, Timer, Stopwatch w/ Laps, World Clock, Alarms |
| Pilot #14 | `nfua-sticky-rs` | 720.9 KB | **0.00 MB** | **13.04 / 3.92 MB** | Coloured Desktop Sticky Notes, checklists, atomic JSON |
| Pilot #14 | `nfua-sound-rs` | 766.6 KB | **0.00 MB** | **13.98 / 4.38 MB** | `mmsys.cpl` Playback/Recording/Sounds/Comms + live meters |
