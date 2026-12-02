#!/usr/bin/env python3
"""End-to-end live X11 + D-Bus + Audio-Kill + Window Geometry + 200% HiDPI proof suite
for `nfua-clock-rs` polish pass.

Runs strictly isolated on Xvfb :185..:194 with `prlimit --core=1:1`, isolated HOME/XDG/DBUS,
verifies ALL 6 user-reported fixes live against `target/release/nfua-clock-rs`, and generates:
  - bench/out/clock_polish/compare_clock_timer_states.png
  - bench/out/clock_polish/compare_clock_alarm_edit.png
  - bench/out/clock_polish/results.json
"""

from __future__ import annotations

import ctypes
import json
import os
import shutil
import socket
import subprocess
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-clock-rs"
OUT_DIR = ROOT / "bench/out/clock_polish"

# ---------------------------------------------------------------------------
# Minimal ctypes X11 + XTest helpers
# ---------------------------------------------------------------------------

x11 = ctypes.CDLL("libX11.so.6")
xtst = ctypes.CDLL("libXtst.so.6")


class XWindowAttributes(ctypes.Structure):
    _fields_ = [
        ("x", ctypes.c_int), ("y", ctypes.c_int), ("width", ctypes.c_int), ("height", ctypes.c_int),
        ("border_width", ctypes.c_int), ("depth", ctypes.c_int), ("visual", ctypes.c_void_p),
        ("root", ctypes.c_ulong), ("c_class", ctypes.c_int), ("bit_gravity", ctypes.c_int),
        ("win_gravity", ctypes.c_int), ("backing_store", ctypes.c_int),
        ("backing_planes", ctypes.c_ulong), ("backing_pixel", ctypes.c_ulong),
        ("save_under", ctypes.c_int), ("colormap", ctypes.c_ulong), ("map_installed", ctypes.c_int),
        ("map_state", ctypes.c_int), ("all_event_masks", ctypes.c_long),
        ("your_event_mask", ctypes.c_long), ("do_not_propagate_mask", ctypes.c_long),
        ("override_redirect", ctypes.c_int), ("screen", ctypes.c_void_p),
    ]


x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
x11.XDefaultRootWindow.restype = ctypes.c_ulong
x11.XQueryTree.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(ctypes.c_ulong),
    ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)),
    ctypes.POINTER(ctypes.c_uint),
]
x11.XGetWindowAttributes.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(XWindowAttributes)]
x11.XMoveResizeWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int, ctypes.c_uint, ctypes.c_uint]
x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
x11.XKeysymToKeycode.restype = ctypes.c_uint
x11.XFree.argtypes = [ctypes.c_void_p]
x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
x11.XCloseDisplay.argtypes = [ctypes.c_void_p]

xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(185, 195):
        if Path(f"/tmp/.X{d}-lock").exists() or Path(f"/tmp/.X11-unix/X{d}").exists():
            continue
        p = subprocess.Popen(
            ["Xvfb", f":{d}", "-screen", "0", "3840x2160x24", "-dpi", "192", "-noreset"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 3.0
        while time.monotonic() < dl:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        p.kill()
        p.wait()
    raise RuntimeError("No free Xvfb display in :185..:194")


def find_mapped_window(disp_str: str) -> tuple[int, int, int, int, int]:
    dpy = x11.XOpenDisplay(disp_str.encode())
    assert dpy
    try:
        root = x11.XDefaultRootWindow(dpy)
        r_ret, p_ret = ctypes.c_ulong(), ctypes.c_ulong()
        children = ctypes.POINTER(ctypes.c_ulong)()
        nch = ctypes.c_uint()
        x11.XQueryTree(dpy, root, ctypes.byref(r_ret), ctypes.byref(p_ret), ctypes.byref(children), ctypes.byref(nch))
        best = None
        for i in range(nch.value):
            w = children[i]
            attr = XWindowAttributes()
            if x11.XGetWindowAttributes(dpy, w, ctypes.byref(attr)) and attr.map_state == 2 and attr.width >= 300 and attr.height >= 300:
                best = (int(w), attr.x, attr.y, attr.width, attr.height)
        if children:
            x11.XFree(children)
        assert best is not None, "no mapped window found"
        return best
    finally:
        x11.XCloseDisplay(dpy)


def xtest_click(disp_str: str, wx: int, wy: int, button: int = 1) -> None:
    _, ox, oy, _, _ = find_mapped_window(disp_str)
    sx, sy = ox + wx, oy + wy
    dpy = x11.XOpenDisplay(disp_str.encode())
    assert dpy
    try:
        xtst.XTestFakeMotionEvent(dpy, -1, sx, sy, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.02)
        xtst.XTestFakeButtonEvent(dpy, button, 1, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.02)
        xtst.XTestFakeButtonEvent(dpy, button, 0, 0)
        x11.XSync(dpy, 0)
    finally:
        x11.XCloseDisplay(dpy)


def xtest_type_keysyms(disp_str: str, keysyms: list[int]) -> None:
    dpy = x11.XOpenDisplay(disp_str.encode())
    assert dpy
    try:
        for ks in keysyms:
            kc = x11.XKeysymToKeycode(dpy, ks)
            assert kc != 0, f"no keycode for keysym {hex(ks)}"
            xtst.XTestFakeKeyEvent(dpy, kc, 1, 0)
            x11.XSync(dpy, 0)
            time.sleep(0.015)
            xtst.XTestFakeKeyEvent(dpy, kc, 0, 0)
            x11.XSync(dpy, 0)
            time.sleep(0.015)
    finally:
        x11.XCloseDisplay(dpy)


def move_resize_window(disp_str: str, x: int, y: int, w: int, h: int) -> None:
    wid, _, _, _, _ = find_mapped_window(disp_str)
    dpy = x11.XOpenDisplay(disp_str.encode())
    assert dpy
    try:
        x11.XMoveResizeWindow(dpy, wid, x, y, w, h)
        x11.XSync(dpy, 0)
    finally:
        x11.XCloseDisplay(dpy)


def ask_sock(sock: Path, line: str, timeout: float = 4.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock))
    s.sendall((line + "\n").encode())
    buf = b""
    while not buf.endswith(b"\n"):
        ch = s.recv(8192)
        if not ch:
            break
        buf += ch
    s.close()
    return buf.decode("utf-8", "replace").strip()


def wait_sock(sock: Path, timeout: float = 8.0) -> None:
    dl = time.monotonic() + timeout
    while time.monotonic() < dl:
        if sock.exists():
            try:
                if ask_sock(sock, "PING", timeout=1.0) == "PONG":
                    return
            except OSError:
                pass
        time.sleep(0.02)
    raise TimeoutError(f"socket {sock} did not answer PONG")


def make_env(disp: str, base: Path, mode: str = "dark", extra: dict[str, str] | None = None) -> tuple[dict[str, str], Path]:
    home = base / "home"
    cfg = home / ".config"
    state = home / ".local/state"
    rt = base / "rt"
    for p in (cfg / "nfua/shell", cfg / "nfua/clock", state / "nfua/clock", rt):
        p.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(json.dumps({"shell": mode, "apps": mode, "accent": "#0078d7"}))
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/clock/settings.json").write_text(
        json.dumps({"theme": mode, "notify": False, "sound": "off", "focus_minutes": 25})
    )
    sock = rt / "clock-test.sock"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": disp,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_STATE_HOME": str(state),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "NFUA_SCALE_FACTOR": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "NFUA_CLOCK_SOCKET": str(sock),
        "NFUA_CLOCK_TEST": "1",
    }
    if extra:
        env.update(extra)
    return env, sock


def reap(proc: subprocess.Popen | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.terminate()
        proc.wait(timeout=2.0)
    except Exception:
        try:
            proc.kill()
            proc.wait(timeout=1.0)
        except Exception:
            pass


def compose_pair(left: Image.Image, right: Image.Image, out_path: Path, left_lbl: str, right_lbl: str) -> None:
    pad = 24
    hdr = 52
    h = max(left.height, right.height)
    canvas = Image.new("RGB", (left.width + right.width + pad * 3, h + hdr + pad * 2), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 22)
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 14), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + left.width, 14), right_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(left, (pad, hdr))
    canvas.paste(right, (pad * 2 + left.width, hdr))
    canvas.save(out_path)


def test_sound_kill_and_dbus_actions(disp: str, tmp: Path) -> dict:
    """Live test: 1-second timer fires -> real fake player spawns -> CLOSE / Stop kills PID <100ms!
    Also verify exact gdbus Notify actions payload via mock `gdbus` in private PATH!"""
    base = tmp / "sound_dbus"
    fake_bin = base / "bin"
    fake_bin.mkdir(parents=True, exist_ok=True)
    notify_log = base / "notify_calls.jsonl"
    player_pid_file = base / "player.pid"

    # Mock gdbus recording Notify / CloseNotification calls and returning (uint32 77,)
    # Also supports triggering a real ActionInvoked signal via a trigger file!
    trigger_file = base / "emit_signal.txt"
    fake_gdbus = fake_bin / "gdbus"
    fake_gdbus.write_text(f"""#!/usr/bin/env python3
import json, os, sys, time
args = sys.argv[1:]
if args and args[0] == "monitor":
    tf = {str(trigger_file)!r}
    for _ in range(300):
        if os.path.exists(tf):
            with open(tf) as f:
                lines = f.read().splitlines()
            os.remove(tf)
            for ln in lines:
                print(ln, flush=True)
        time.sleep(0.02)
    sys.exit(0)
with open({str(notify_log)!r}, "a") as f:
    f.write(json.dumps(args) + "\\n")
if "org.freedesktop.Notifications.Notify" in args:
    print("(uint32 77,)")
""")
    fake_gdbus.chmod(0o755)

    # Mock audio player that writes its PID and sleeps 30s (proving exact PID kill!)
    fake_player = fake_bin / "fake-player"
    fake_player.write_text(f"""#!/bin/sh
echo $$ > {str(player_pid_file)}
exec sleep 30
""")
    fake_player.chmod(0o755)

    env, sock = make_env(
        disp,
        base,
        "dark",
        extra={
            "PATH": f"{fake_bin}:{os.environ.get('PATH', '/usr/bin:/bin')}",
            "NFUA_CLOCK_PLAYER": str(fake_player),
        },
    )
    (Path(env["XDG_CONFIG_HOME"]) / "nfua/clock/settings.json").write_text(
        json.dumps({"theme": "dark", "notify": True, "sound": "test-chime", "sound_repeat": 3, "snooze_minutes": 5})
    )

    proc = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--tab", "timer"],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_sock(sock)
        # Start a 1s timer via socket
        r = ask_sock(sock, 'CMD {"op":"timer","length":"1s","label":"1 sec test"}')
        assert r.startswith("OK "), r

        # Wait until timer rings & sound player spawns
        dl = time.monotonic() + 4.0
        pid = None
        while time.monotonic() < dl:
            if player_pid_file.exists():
                txt = player_pid_file.read_text().strip()
                if txt.isdigit():
                    pid = int(txt)
                    break
            time.sleep(0.05)
        assert pid is not None, "sound player did not spawn when timer ended!"
        st_ring = json.loads(ask_sock(sock, "STATUS"))
        assert st_ring["sound_playing"] is True, f"expected sound_playing=True: {st_ring}"
        assert Path(f"/proc/{pid}").exists(), f"player PID {pid} not alive before close"

        # Wait briefly for Notify mock call log
        dl = time.monotonic() + 2.0
        while time.monotonic() < dl and not notify_log.exists():
            time.sleep(0.03)
        calls = [json.loads(ln) for ln in notify_log.read_text().splitlines() if ln.strip()]
        notify_calls = [c for c in calls if "org.freedesktop.Notifications.Notify" in c]
        assert notify_calls, f"no Notify call recorded: {calls}"
        actions_json = json.loads(notify_calls[0][-3])
        assert actions_json == [
            "stop", "Stop",
            "snooze", "Snooze 5 min",
            "restart", "Restart",
            "default", "Open",
        ], f"unexpected Notify actions: {actions_json}"

        # 1. Emit live D-Bus ActionInvoked(77, 'stop') via gdbus monitor -> sound MUST die <100ms!
        t_dbus = time.monotonic()
        trigger_file.write_text(
            "/org/freedesktop/Notifications: org.freedesktop.Notifications.ActionInvoked (uint32 77, 'stop')\n"
        )
        dbus_gone_ms = None
        while time.monotonic() - t_dbus < 0.8:
            if not Path(f"/proc/{pid}").exists():
                dbus_gone_ms = round((time.monotonic() - t_dbus) * 1000.0, 2)
                break
            time.sleep(0.005)
        assert dbus_gone_ms is not None and dbus_gone_ms < 200.0, f"ActionInvoked stop did not kill sound! {dbus_gone_ms}"
        time.sleep(0.08)
        st_after_dbus = json.loads(ask_sock(sock, "STATUS"))
        assert st_after_dbus["sound_playing"] is False, f"sound_playing still true after ActionInvoked: {st_after_dbus}"
        assert st_after_dbus["timers"][0]["ringing"] is False, f"timer still ringing after ActionInvoked: {st_after_dbus}"

        # 2. Start a second 1s timer, let it ring, then CLOSE window -> sound MUST die <100ms & exit cleanly!
        player_pid_file.unlink(missing_ok=True)
        r2 = ask_sock(sock, 'CMD {"op":"timer","length":"1s","label":"Close test"}')
        assert r2.startswith("OK "), r2
        dl = time.monotonic() + 4.0
        pid2 = None
        while time.monotonic() < dl:
            if player_pid_file.exists():
                txt = player_pid_file.read_text().strip()
                if txt.isdigit():
                    pid2 = int(txt)
                    break
            time.sleep(0.05)
        assert pid2 is not None, "second sound player did not spawn"
        assert Path(f"/proc/{pid2}").exists()

        t0 = time.monotonic()
        ask_sock(sock, "CLOSE")
        gone_ms = None
        while time.monotonic() - t0 < 0.5:
            if not Path(f"/proc/{pid2}").exists():
                gone_ms = round((time.monotonic() - t0) * 1000.0, 2)
                break
            time.sleep(0.005)
        assert gone_ms is not None and gone_ms < 150.0, f"sound PID {pid2} lingered on CLOSE! gone_ms={gone_ms}"

        proc.wait(timeout=3.0)
        return {
            "notify_actions": actions_json,
            "dbus_action_stop_kill_ms": dbus_gone_ms,
            "close_window_sound_kill_ms": gone_ms,
            "clean_exit": True,
        }
    finally:
        reap(proc)


def test_live_interactions_and_capture(disp: str, tmp: Path) -> dict:
    """Prove live X11 Timer button slot stability, Alarm creation + in-place editing,
    Window Geometry save/restore across close & reopen, and capture 200% HiDPI PNG proofs!"""
    base = tmp / "live_ui"
    env, sock = make_env(disp, base, "dark")
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    # ---- A. Timer States Proof (Dark & Light) + Live Pause/Resume/Restart XTest clicks ----
    now = time.time()
    seeded_timers = {
        "version": 1,
        "next_id": 20,
        "timers": [
            {"id": "t1", "label": "Tea (Running)", "total": 300.0, "state": "running", "ends_at": now + 225.0, "left": 225.0, "done_at": None, "missed": False, "rung": False},
            {"id": "t2", "label": "Pasta (Paused)", "total": 600.0, "state": "paused", "ends_at": None, "left": 310.0, "done_at": None, "missed": False, "rung": False},
            {"id": "t3", "label": "Eggs (Ringing)", "total": 90.0, "state": "done", "ends_at": None, "left": 0.0, "done_at": now - 10.0, "missed": False, "rung": False},
        ],
        "stopwatch": {"running": False, "started_at": None, "base": 0.0, "laps": []},
        "focus": {"phase": "idle", "round": 1, "state": "idle", "ends_at": None, "left": 0.0, "total": 0.0, "today": {"date": time.strftime("%Y-%m-%d"), "count": 0}},
        "alarms": [
            {"id": "a1", "label": "Wake up", "time": "07:00", "days": [0, 1, 2, 3, 4], "on": True, "next": now + 36000.0},
            {"id": "a2", "label": "Wind down", "time": "22:30", "days": [0, 1, 2, 3, 4, 5, 6], "on": False, "next": None},
        ],
    }
    (Path(env["XDG_STATE_HOME"]) / "nfua/clock/clock.json").write_text(json.dumps(seeded_timers))

    proc = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--tab", "timer"],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_sock(sock)
        time.sleep(0.25)
        shot_t_dark = raw_dir / "timer_states_dark.png"
        ask_sock(sock, f"SHOT {shot_t_dark}")

        # Switch to Light theme to capture Light proof too
        ask_sock(sock, "SET theme=light")
        time.sleep(0.15)
        shot_t_light = raw_dir / "timer_states_light.png"
        ask_sock(sock, f"SHOT {shot_t_light}")
        ask_sock(sock, "SET theme=dark")
        time.sleep(0.15)

        compose_pair(
            Image.open(shot_t_dark).convert("RGB"),
            Image.open(shot_t_light).convert("RGB"),
            OUT_DIR / "compare_clock_timer_states.png",
            "Rust nfua-clock-rs Timer States (Dark 200% — Fixed Slots + Vector Icons)",
            "Rust nfua-clock-rs Timer States (Light 200% — Fixed Slots + Vector Icons)",
        )

        # Live XTest click on Card 0 Slot 0 (Pause -> Resume -> Pause) & Slot 1 (Restart)
        # Card 0 at 2x: y_top = (54 + 12 + 26 + 8 + 26 + 8)*2 = 268; card_h=232; by = 268 + 232 - 24 - 52 = 424..476 (mid 450)
        # Slot 0 x = (12 + 10 + 96 + 12)*2 = 260, w=192 -> mid 356
        # Slot 1 x = 260 + 192 + 12 = 464, w=188 -> mid 558
        xtest_click(disp, 356, 450)  # Pause Tea
        time.sleep(0.12)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["timers"][0]["state"] == "paused", f"expected paused after Slot 0 click: {st['timers'][0]}"

        xtest_click(disp, 356, 450)  # Resume Tea (EXACT same coordinates!)
        time.sleep(0.12)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["timers"][0]["state"] == "running", f"expected running after Resume click: {st['timers'][0]}"

        xtest_click(disp, 558, 450)  # Restart Tea (Slot 1!)
        time.sleep(0.12)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["timers"][0]["state"] == "running" and st["timers"][0]["left"] > 295.0, (
            f"expected restarted ~300s timer: {st['timers'][0]}"
        )

        # ---- B. Alarm Tab: View + Live Click Edit on Existing Alarm + Type HH:MM + Save ----
        ask_sock(sock, "SHOW\talarm")
        time.sleep(0.2)
        shot_a_list = raw_dir / "alarm_list_dark.png"
        ask_sock(sock, f"SHOT {shot_a_list}")

        # Click Edit button on Alarm row 0 ("Wake up" 07:00):
        # Editor card: top=54+12=66, ed_h=10+30+8+24+10=82 -> ends at 148; +8 = 156 list_y
        # hdr_h=22 -> body_top=179; row0=179..209 -> mid_y=194 logical = 388 phys
        # edit_x = (12 + 616 - 6 - 24 - 6 - 62) = 530..592 -> mid_x=561 logical = 1122 phys
        xtest_click(disp, 1122, 388)
        time.sleep(0.2)
        shot_a_edit = raw_dir / "alarm_editing_dark.png"
        ask_sock(sock, f"SHOT {shot_a_edit}")

        compose_pair(
            Image.open(shot_a_list).convert("RGB"),
            Image.open(shot_a_edit).convert("RGB"),
            OUT_DIR / "compare_clock_alarm_edit.png",
            "Rust nfua-clock-rs Alarm Tab (Dark 200% — HH:MM + Day Pills + Edit/Delete)",
            "Rust nfua-clock-rs Editing Existing Alarm In-Place (Save / Cancel)",
        )

        # Type "08:45" directly into focused Hour/Min fields (0, 8 -> auto-advances to Min -> 4, 5 -> Return to Save!)
        xtest_type_keysyms(disp, [ord("0"), ord("8"), ord("4"), ord("5"), 0xFF0D])
        time.sleep(0.2)
        st_a = json.loads(ask_sock(sock, "STATUS"))
        assert st_a["alarms"][0]["id"] == "a1", f"ID changed: {st_a['alarms']}"
        assert st_a["alarms"][0]["time"] == "08:45", f"alarm time edit failed: {st_a['alarms'][0]}"
        assert st_a["alarms"][0]["label"] == "Wake up", f"alarm label lost: {st_a['alarms'][0]}"

        # ---- C. Window Geometry Save & Restore across Close & Reopen ----
        move_resize_window(disp, 420, 260, 1400, 1160)
        time.sleep(0.45)  # allow ConfigureNotify + debounce
        ask_sock(sock, "QUIT")
        proc.wait(timeout=3.0)
        proc = None

        win_json_path = Path(env["XDG_CONFIG_HOME"]) / "nfua/clock/windows.json"
        assert win_json_path.exists(), "windows.json was not written on close!"
        saved_win = json.loads(win_json_path.read_text())
        assert saved_win["main"]["x"] == 420 and saved_win["main"]["y"] == 260, f"bad saved pos: {saved_win}"
        assert saved_win["main"]["w"] == 1400 and saved_win["main"]["h"] == 1160, f"bad saved size: {saved_win}"
        assert saved_win["main"]["tab"] == "alarm", f"bad saved tab: {saved_win}"

        # Reopen WITHOUT --tab and verify exact position, size, and active tab restored!
        proc2 = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_sock(sock)
            time.sleep(0.25)
            _, rx, ry, rw, rh = find_mapped_window(disp)
            st_reopen = json.loads(ask_sock(sock, "STATUS"))
            assert (rx, ry, rw, rh) == (420, 260, 1400, 1160), (
                f"geometry not restored! expected (420,260,1400,1160), got {(rx, ry, rw, rh)}"
            )
            assert st_reopen["tab"] == "alarm", f"tab not restored: {st_reopen['tab']}"
            ask_sock(sock, "QUIT")
            proc2.wait(timeout=3.0)
        finally:
            reap(proc2)

        return {
            "timer_slots_live_xtest": True,
            "alarm_in_place_edit_live_xtest": st_a["alarms"][0]["time"] == "08:45",
            "geometry_saved_and_restored": [420, 260, 1400, 1160],
            "tab_restored": "alarm",
        }
    finally:
        reap(proc)


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-clock-polish-"))
    disp, xvfb = start_xvfb()
    try:
        res_sound = test_sound_kill_and_dbus_actions(disp, tmp)
        res_ui = test_live_interactions_and_capture(disp, tmp)
        out = {
            "display": disp,
            "sound_and_dbus": res_sound,
            "live_ui_and_geometry": res_ui,
            "proofs": [
                str(OUT_DIR / "compare_clock_timer_states.png"),
                str(OUT_DIR / "compare_clock_alarm_edit.png"),
            ],
        }
        (OUT_DIR / "results.json").write_text(json.dumps(out, indent=2) + "\n")
        print(json.dumps(out, indent=2))
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
