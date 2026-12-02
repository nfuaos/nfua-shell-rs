# NFUA OS Shared Rust Toolkit (`nfua-common-rs`)

Drop-in desktop modules for NFUA OS native X11 Rust apps. Every module is zero-dependency
beyond the workspace baseline (`x11rb`, `serde_json`, `libc`, `tiny-skia`, `png`, `resvg`),
200% HiDPI-ready, compositor-off flicker-free, and backwards-compatible across the workspace.

---

## 1. `window_geom` — Drift-Free Window Geometry & Zero-Flash Placement

Persists outer frame coordinates (`~/.config/nfua/<app>/windows.json`) in both logical and
exact physical pixels (zero rounding drift at 200% HiDPI), subtracts `_NET_FRAME_EXTENTS`
(with reparented WM frame fallback), clamps to `_NET_WORKAREA`, and applies 18-word ICCCM
`WM_NORMAL_HINTS` (`NorthWestGravity`) before mapping.

```rust
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use x11rb::protocol::xproto::EventMask;

let store = WindowGeomStore::for_app("nfua-myapp")?;
let g = store.load("main", scale).unwrap_or(SavedGeom::new(160, 120, 1100, 720, false, scale));
let (x, y, w, h) = window_geom::clamp_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, 400, 300);
let win = window_geom::create_zero_flicker_window(
    &conn, screen_num, x, y, w, h, 400, 300, None,
    EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS,
)?;
// Paint initial frame into ShmSurface, then map_window(win.window) + surf.present(...)
// On close:
if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window) {
    let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
}
```

Helpers also included: `apply_normal_hints`, `set_always_on_top`, `raise_and_activate`,
`set_window_title`, `set_wm_class`, `read_frame_extents`, `is_maximized`.

---

## 2. `xcursor` — Native HiDPI Desktop-Themed Xcursor Manager

Loads real desktop-themed HiDPI Xcursors via `dlopen("libXcursor.so.1")` + XRender
`create_cursor` (48 px default at 200% scale, pure-Rust ARGB32 fallback if `libXcursor.so.1`
is missing, `Arrow` resets to `x11rb::NONE`, `Blank` is a 1×1 transparent cursor). Lazily
caches cursor XIDs and skips redundant `change_window_attributes` calls.

```rust
use nfua_common_rs::xcursor::{CursorKind, CursorManager};

let mut cursors = CursorManager::new(&conn, screen_num, scale);
cursors.set(&conn, win, CursorKind::Text);   // cached HiDPI themed I-beam
cursors.set(&conn, win, CursorKind::Arrow);  // resets to x11rb::NONE (desktop arrow)
cursors.release(&conn);                      // free cached X11 cursors on shutdown
```

Available variants: `Arrow`, `Text`, `Pointer`, `Grab`, `Grabbing`, `Crosshair`,
`ResizeEW`, `ResizeNS`, `ResizeNWSE`, `ResizeNESW`, `Wait`, `Blank`.

---

## 3. `wheel` — Discrete Mouse Wheel Burst Coalescer

Collapses rapid same-direction X11 `Button4`/`Button5`/`Button6`/`Button7` bursts within
`WHEEL_BURST_MS` (`45 ms`, checked on both monotonic `Instant` and X11 server timestamp)
into **exactly one** step per physical wheel notch while accepting direction reversals
immediately.

```rust
use nfua_common_rs::wheel::WheelCoalescer;

let mut wheel = WheelCoalescer::new();
if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
    if wheel.accept(dir, bp.time) { step_zoom(dir); }
}
```

---

## 4. `clipboard` — Native X11 `CLIPBOARD` & `PRIMARY` Manager

Handles plain UTF-8 text, rich HTML (`text/html`), PNG images (`image/png`), URI lists
(`text/uri-list`), `TARGETS`, and `PRIMARY` with an instant self-owner fast path and
bounded-timeout `convert_selection` reader.

```rust
use std::time::Duration;
use nfua_common_rs::clipboard::ClipboardManager;

let mut clip = ClipboardManager::new(&conn)?;
clip.set_text(&conn, win, "Copied text".into());
// Inside X11 event loop:
// Event::SelectionRequest(req) => { clip.handle_selection_request(&conn, &req); }
// Event::SelectionClear(ev)    => clip.handle_selection_clear(&ev),
let pasted = clip.read_text(&conn, win, false, Duration::from_millis(200));
```

Rich/image/primary helpers: `set_rich`, `set_png`, `set_uri_list`, `set_primary`,
`read_target`, `has_owner`.

---

## 5. `xdnd` — Full X11 XDND v5 Drag-and-Drop Target

Advertises `XdndAware = 5`, replies `XdndStatus` (`XdndActionCopy`) on hover, requests
`text/uri-list` on drop, decodes `file://` URIs with full UTF-8 `%XX` percent-decoding,
and sends `XdndFinished` back to the source window.

```rust
use nfua_common_rs::xdnd::{XdndEvent, XdndTarget};

let mut xdnd = XdndTarget::new(&conn)?;
xdnd.advertise(&conn, win)?;
// Event::ClientMessage(ev) => match xdnd.handle_client_message(&conn, win, &ev) { ... }
// Event::SelectionNotify(ev) => if let Some(paths) = xdnd.handle_selection_notify(&conn, win, &ev) { open(paths); }
```

---

## 6. `dialogs` — Native 200% HiDPI Modal Dialogs (Light + Dark, Sharp 90° Logo)

Zero-flicker MIT-SHM modal dialogs with strict 90° sharp-corner 3×3 NFUA emblem
(`draw_nfua_logo_3x3`, `#2b9df4` outer squares + `#ffd60a` center square, `rx=0` always),
uncomposited parent expose repaints, and full keyboard navigation.

```rust
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts, UnsavedChoice};

match dialogs::show_unsaved_changes_dialog(&conn, screen_num, win, &mut text, scale, light, "notes.txt", &mut repaint) {
    UnsavedChoice::Save => save_doc(),
    UnsavedChoice::DontSave => close_doc(),
    UnsavedChoice::Cancel => {}
}

let ok = dialogs::show_confirm_dialog(&conn, screen_num, win, &mut text, scale, light, &ConfirmOpts {
    title: "Reset Profile", heading: "Reset all settings?", body: "Defaults will be restored.",
    confirm_label: "Reset", cancel_label: "Cancel", danger: true,
}, &mut repaint);

dialogs::show_about_dialog(&conn, screen_num, win, &mut text, scale, light, &AboutInfo {
    app_name: "My App", version: "1.0.0", summary: "Fast native desktop utility.",
    bullets: &["200% HiDPI crisp rendering"], shortcuts: &[("Ctrl+S", "Save")], footer: "NFUA OS",
}, &mut repaint);

dialogs::show_shortcuts_dialog(
    &conn, screen_num, win, &mut text, scale, light, "Keyboard Shortcuts",
    &[("File", &[("Ctrl+O", "Open"), ("Ctrl+S", "Save")])], &mut repaint,
);
```

---

## 7. `context_menu::show_menubar_menu_with_expose` — Zero-Flicker Menubar Dropdowns

Override-redirect menubar dropdown with RAII keyboard/pointer grabs, nested submenus,
instant horizontal flyover between top-level menubar headers, and `on_host_expose`
repaints so uncomposited X11 hosts never leave ghost submenu pixels.

```rust
use nfua_common_rs::context_menu::{show_menubar_menu_with_expose, MenuItem, MenuOutcome};

let items = vec![
    MenuItem::action("new", "New").with_shortcut("Ctrl+N"),
    MenuItem::Separator,
    MenuItem::action("quit", "Exit").with_shortcut("Alt+F4"),
];
match show_menubar_menu_with_expose(
    &conn, screen_num, &mut text, &mut icons, &items, anchor_x, anchor_y,
    scale, None, Some(light), Some(&mut repaint), &menubar_rects, active_idx,
) {
    MenuOutcome::Picked(id) => run_action(&id),
    MenuOutcome::SwitchMenu(next_idx) => open_menu(next_idx),
    MenuOutcome::Closed => {}
}
```
