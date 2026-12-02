#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency + live X11 XTest interaction benchmark:
Python `nfua-clock` (left) vs Rust `nfua-clock-rs` (right) at 200% HiDPI (3840x2160 @ 192 DPI).

Strictly isolated on private Xvfb display (:150..:159) with `prlimit --core=1:1`,
isolated HOME/XDG_CONFIG_HOME/XDG_STATE_HOME/XDG_RUNTIME_DIR, and zero leftover processes.
Never touches :0 or live user configs.
"""

from __future__ import annotations

import ctypes
import json
import os
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-clock-rs"
PY_BIN = Path(shutil.which("nfua-clock") or (Path.home() / ".local/bin/nfua-clock"))
OUT_DIR = ROOT / "bench/out/clock_1to1"

# ---------------------------------------------------------------------------
# Minimal ctypes X11 + XTest helpers (zero external tools needed)
# ---------------------------------------------------------------------------

x11 = ctypes.CDLL("libX11.so.6")
xtst = ctypes.CDLL("libXtst.so.6")


class XImage(ctypes.Structure):
    _fields_ = [
        ("width", ctypes.c_int), ("height", ctypes.c_int), ("xoffset", ctypes.c_int),
        ("format", ctypes.c_int), ("data", ctypes.c_void_p), ("byte_order", ctypes.c_int),
        ("bitmap_unit", ctypes.c_int), ("bitmap_bit_order", ctypes.c_int),
        ("bitmap_pad", ctypes.c_int), ("depth", ctypes.c_int), ("bytes_per_line", ctypes.c_int),
        ("bits_per_pixel", ctypes.c_int), ("red_mask", ctypes.c_ulong),
        ("green_mask", ctypes.c_ulong), ("blue_mask", ctypes.c_ulong),
    ]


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
x11.XGetImage.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
    ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_int,
]
x11.XGetImage.restype = ctypes.POINTER(XImage)
x11.XFree.argtypes = [ctypes.c_void_p]
x11.XFlush.argtypes = [ctypes.c_void_p]
x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
x11.XCloseDisplay.argtypes = [ctypes.c_void_p]

xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]


def find_mapped_window(disp_str: str) -> tuple[int, int, int, int, int]:
    """Return (wid, x, y, w, h) of the top mapped application window."""
    dpy = x11.XOpenDisplay(disp_str.encode())
    assert dpy, f"XOpenDisplay failed on {disp_str}"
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
        assert best is not None, "no mapped window >= 300x300 found"
        return best
    finally:
        x11.XCloseDisplay(dpy)


def grab_window_pil(disp_str: str) -> Image.Image:
    wid, _, _, w, h = find_mapped_window(disp_str)
    dpy = x11.XOpenDisplay(disp_str.encode())
    assert dpy
    try:
        img_p = x11.XGetImage(dpy, wid, 0, 0, w, h, 0xFFFFFFFF, 2)
        assert img_p
        img = img_p.contents
        raw = ctypes.string_at(img.data, img.bytes_per_line * img.height)
        pil = Image.frombuffer("RGB", (img.width, img.height), raw, "raw", "BGRX", img.bytes_per_line, 1).copy()
        x11.XFree(img_p)
        return pil
    finally:
        x11.XCloseDisplay(dpy)


def xtest_click_window(disp_str: str, wx: int, wy: int, button: int = 1) -> None:
    """Send a real XTest motion + button press + release at window-relative `(wx, wy)`."""
    _, ox, oy, _, _ = find_mapped_window(disp_str)
    sx, sy = ox + wx, oy + wy
    dpy = x11.XOpenDisplay(disp_str.encode())
    assert dpy
    try:
        xtst.XTestFakeMotionEvent(dpy, -1, sx, sy, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.03)
        xtst.XTestFakeButtonEvent(dpy, button, 1, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.03)
        xtst.XTestFakeButtonEvent(dpy, button, 0, 0)
        x11.XSync(dpy, 0)
    finally:
        x11.XCloseDisplay(dpy)


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    """Return (VmRSS_MB, PSS_MB, VmHWM_MB)."""
    rss_kb = pss_kb = hwm_kb = 0.0
    try:
        for ln in Path(f"/proc/{pid}/status").read_text().splitlines():
            if ln.startswith("VmRSS:"):
                rss_kb = float(ln.split()[1])
            elif ln.startswith("VmHWM:"):
                hwm_kb = float(ln.split()[1])
    except OSError:
        pass
    try:
        for ln in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if ln.startswith("Pss:"):
                pss_kb = float(ln.split()[1])
                break
    except OSError:
        pass
    return (round(rss_kb / 1024.0, 2), round(pss_kb / 1024.0, 2), round(hwm_kb / 1024.0, 2))


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(150, 160):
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
    raise RuntimeError("No free Xvfb display in :150..:159")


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


def wait_sock(sock: Path, expected: tuple[str, ...], timeout: float = 8.0) -> float:
    t0 = time.monotonic()
    dl = t0 + timeout
    while time.monotonic() < dl:
        if sock.exists():
            try:
                r = ask_sock(sock, "PING", timeout=1.0)
                if r in expected:
                    return round((time.monotonic() - t0) * 1000.0, 2)
            except OSError:
                pass
        time.sleep(0.01)
    raise TimeoutError(f"socket {sock} did not answer {expected}")


def seed_env(disp: str, base: Path, mode: str, seed_state: bool = True) -> tuple[dict[str, str], Path]:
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
    if seed_state:
        now = time.time()
        clock_state = {
            "version": 1,
            "next_id": 10,
            "timers": [
                {
                    "id": "t1",
                    "label": "5 min timer",
                    "total": 300.0,
                    "state": "paused",
                    "ends_at": None,
                    "left": 270.0,
                    "done_at": None,
                    "missed": False,
                    "rung": False,
                },
                {
                    "id": "t2",
                    "label": "Eggs",
                    "total": 90.0,
                    "state": "done",
                    "ends_at": None,
                    "left": 0.0,
                    "done_at": now - 15.0,
                    "missed": False,
                    "rung": False,
                },
            ],
            "stopwatch": {
                "running": False,
                "started_at": None,
                "base": 10.21,
                "laps": [3.21, 5.21, 10.21],
            },
            "focus": {
                "phase": "idle",
                "round": 1,
                "state": "idle",
                "ends_at": None,
                "left": 0.0,
                "total": 0.0,
                "today": {"date": time.strftime("%Y-%m-%d"), "count": 2},
            },
            "alarms": [
                {
                    "id": "a1",
                    "label": "Wake up",
                    "time": "07:00",
                    "days": [0, 1, 2, 3, 4],
                    "on": True,
                    "next": now + 36000.0,
                },
                {
                    "id": "a2",
                    "label": "Wind down",
                    "time": "22:30",
                    "days": [0, 1, 2, 3, 4, 5, 6],
                    "on": False,
                    "next": None,
                },
            ],
        }
        (state / "nfua/clock/clock.json").write_text(json.dumps(clock_state))

    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": disp,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_STATE_HOME": str(state),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCALE_FACTOR": "2",
        "QT_SCREEN_SCALE_FACTORS": "2",
        "GDK_SCALE": "2",
        "NFUA_SCALE_FACTOR": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
    }
    sock = rt / f"nfua-clock-{os.getuid()}.sock"
    return env, sock


def compose_side_by_side(
    left_im: Image.Image,
    right_im: Image.Image,
    out_path: Path,
    left_lbl: str,
    right_lbl: str,
) -> None:
    pad = 24
    hdr = 52
    h = max(left_im.height, right_im.height)
    canvas = Image.new("RGB", (left_im.width + right_im.width + pad * 3, h + hdr + pad * 2), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 24)
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 14), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + left_im.width, 14), right_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(left_im, (pad, hdr))
    canvas.paste(right_im, (pad * 2 + left_im.width, hdr))
    canvas.save(out_path)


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


def run_xtest_interactions(disp: str, tmp: Path) -> dict:
    """Prove 100% live interactive clicking & ticking via real X11 XTest events!"""
    env, sock = seed_env(disp, tmp / "xtest_live", "dark", seed_state=False)
    sock = Path(env["XDG_RUNTIME_DIR"]) / "xtest-clock.sock"
    env["NFUA_CLOCK_SOCKET"] = str(sock)
    proc = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--tab", "timer"],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_sock(sock, ("PONG",))
        time.sleep(0.2)
        _, _, _, w, h = find_mapped_window(disp)
        assert (w, h) == (1280, 1120), f"expected 1280x1120 at 200%, got {(w, h)}"

        # 1. TIMER TAB: Click '5 min' preset (3rd preset button: x = 12 + 2*(78+6) + 39 = 219 logical = 438 phys, y = 54+12+12 = 78 logical = 156 phys)
        xtest_click_window(disp, 438, 156)
        time.sleep(0.15)
        st1 = json.loads(ask_sock(sock, "STATUS"))
        assert len(st1["timers"]) == 1, f"preset click should create 1 timer, got {st1['timers']}"
        assert st1["timers"][0]["state"] == "running", f"timer should be running: {st1['timers'][0]}"
        left_start = st1["timers"][0]["left"]
        time.sleep(1.25)
        st2 = json.loads(ask_sock(sock, "STATUS"))
        left_after = st2["timers"][0]["left"]
        assert left_after < left_start - 0.9, f"timer did not tick down! {left_start} -> {left_after}"

        # Click card Pause button: card starts at y_logical = 54+12+25+8+25+8 = 132 -> y_phys=264;
        # card_h = 116 -> buttons at y_logical = 132 + 116 - 12 - 25 = 211..236 (mid 223 -> 446 phys);
        # col_x = 12 + 10 + 96 + 12 = 130, main_w = 78 (mid 169 -> 338 phys)
        xtest_click_window(disp, 338, 446)
        time.sleep(0.15)
        st3 = json.loads(ask_sock(sock, "STATUS"))
        assert st3["timers"][0]["state"] == "paused", f"card Pause click failed: {st3['timers'][0]}"
        paused_left = st3["timers"][0]["left"]
        time.sleep(0.45)
        st4 = json.loads(ask_sock(sock, "STATUS"))
        assert abs(st4["timers"][0]["left"] - paused_left) < 0.05, "paused timer kept ticking!"

        # 2. STOPWATCH TAB: Click Stopwatch tab (tab 1 is around x=260 phys, y=80 phys)
        xtest_click_window(disp, 260, 80)
        time.sleep(0.15)
        st_sw0 = json.loads(ask_sock(sock, "STATUS"))
        assert st_sw0["tab"] == "stopwatch", f"expected stopwatch tab, got {st_sw0['tab']}"

        # Click Start button (centered: total_w=274 logical -> bx0=(640-274)/2=183, w_go=78 -> mid 222 = 444 phys; y ~ 292 phys)
        xtest_click_window(disp, 444, 294)
        time.sleep(0.55)
        # Click Lap button (bx0 + 78 + 10 = 271, mid 310 = 620 phys)
        xtest_click_window(disp, 620, 294)
        time.sleep(0.1)
        st_sw1 = json.loads(ask_sock(sock, "STATUS"))
        assert st_sw1["stopwatch"]["running"] is True, f"stopwatch not running: {st_sw1['stopwatch']}"
        assert st_sw1["stopwatch"]["elapsed"] > 0.4, f"stopwatch did not tick: {st_sw1['stopwatch']}"
        assert len(st_sw1["stopwatch"]["laps"]) == 1, f"lap #1 not recorded: {st_sw1['stopwatch']}"

        # Click Stop (same button x=444), then Reset (same button x=620)
        xtest_click_window(disp, 444, 294)
        time.sleep(0.1)
        xtest_click_window(disp, 620, 294)
        time.sleep(0.1)
        st_sw2 = json.loads(ask_sock(sock, "STATUS"))
        assert st_sw2["stopwatch"]["running"] is False
        assert st_sw2["stopwatch"]["elapsed"] == 0.0, f"reset failed: {st_sw2['stopwatch']}"
        assert len(st_sw2["stopwatch"]["laps"]) == 0, f"laps not cleared: {st_sw2['stopwatch']}"

        # 3. FOCUS TAB: Click Focus tab (x=480 phys, y=80 phys)
        xtest_click_window(disp, 480, 80)
        time.sleep(0.15)
        st_f0 = json.loads(ask_sock(sock, "STATUS"))
        assert st_f0["tab"] == "focus", f"expected focus tab, got {st_f0['tab']}"

        # Click Start focus button (pad=16, bw=108 -> mid 70 = 140 phys; y ~ 676 phys)
        xtest_click_window(disp, 140, 676)
        time.sleep(0.6)
        st_f1 = json.loads(ask_sock(sock, "STATUS"))
        assert st_f1["focus"]["state"] == "running", f"focus did not start: {st_f1['focus']}"
        assert st_f1["focus"]["left"] < 1499.7, f"focus did not tick: {st_f1['focus']}"

        # Click Focus (minutes) SpinBox Up arrow (right_x=378, right_w=246, spin_x=536..616, up btn at x=607=1214 phys, y=97=194 phys)
        xtest_click_window(disp, 1214, 198)
        time.sleep(0.15)
        saved_settings = json.loads((Path(env["XDG_CONFIG_HOME"]) / "nfua/clock/settings.json").read_text())
        assert saved_settings.get("focus_minutes") == 26, f"spinbox up failed: {saved_settings}"

        # 4. ALARM TAB: Click Alarm tab (x=660 phys, y=80 phys)
        xtest_click_window(disp, 660, 80)
        time.sleep(0.15)
        st_a0 = json.loads(ask_sock(sock, "STATUS"))
        assert st_a0["tab"] == "alarm", f"expected alarm tab, got {st_a0['tab']}"

        # Click Add alarm button (x = 544..628 logical -> mid 586 = 1172 phys, y = 80 logical = 160 phys)
        xtest_click_window(disp, 1172, 160)
        time.sleep(0.15)
        st_a1 = json.loads(ask_sock(sock, "STATUS"))
        assert len(st_a1["alarms"]) == 1 and st_a1["alarms"][0]["on"] is True, f"add alarm failed: {st_a1['alarms']}"

        # Click Alarm row 0 On checkbox (list_y = 54+12+29+8=103, hdr=22, row0=126..150 -> mid 138 = 276 phys; col0 x=18..32 -> 50 phys)
        xtest_click_window(disp, 50, 276)
        time.sleep(0.15)
        st_a2 = json.loads(ask_sock(sock, "STATUS"))
        assert st_a2["alarms"][0]["on"] is False, f"alarm toggle off failed: {st_a2['alarms']}"

        xtest_click_window(disp, 50, 276)
        time.sleep(0.15)
        st_a3 = json.loads(ask_sock(sock, "STATUS"))
        assert st_a3["alarms"][0]["on"] is True, f"alarm toggle on failed: {st_a3['alarms']}"

        # 5. Live View -> Theme: Light menu test
        xtest_click_window(disp, 116, 22)  # View menu
        time.sleep(0.1)
        xtest_click_window(disp, 140, 120)  # Theme: Light (row 2)
        time.sleep(0.15)
        st_th = json.loads(ask_sock(sock, "STATUS"))
        assert st_th["theme"] == "light", f"theme menu switch failed: {st_th}"

        ask_sock(sock, "QUIT")
        proc.wait(timeout=3.0)
        return {
            "passed": True,
            "timer_tick_delta_s": round(left_start - left_after, 3),
            "timer_paused_verified": True,
            "stopwatch_elapsed_at_lap_s": st_sw1["stopwatch"]["elapsed"],
            "stopwatch_lap_recorded": True,
            "stopwatch_reset_zero": True,
            "focus_tick_left_s": st_f1["focus"]["left"],
            "focus_spinbox_saved": saved_settings.get("focus_minutes"),
            "alarm_added_and_toggled": True,
            "theme_live_switch": True,
        }
    finally:
        reap(proc)


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_BIN.exists():
        raise SystemExit(f"Python reference binary not found: {PY_BIN}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-clock-"))
    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        # ---- A. Measure & Capture Python nfua-clock (Dark + Light) ----
        py_metrics: dict = {}
        py_shots: dict[tuple[str, str], Image.Image] = {}
        for mode in ("dark", "light"):
            env, sock = seed_env(disp, tmp / f"py_{mode}", mode, seed_state=True)
            t0 = time.monotonic()
            proc = subprocess.Popen(
                ["prlimit", "--core=1:1", str(PY_BIN), "--tab", "timer"],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(proc)
            cold_ms = wait_sock(sock, ("OK", "PONG"))
            time.sleep(0.5)
            rss, pss, hwm = read_mem_mb(proc.pid)

            tab_lat = []
            for tab in ("timer", "stopwatch", "focus", "alarm"):
                ts = time.monotonic()
                ask_sock(sock, f"SHOW\t{tab}")
                tab_lat.append((time.monotonic() - ts) * 1000.0)
                time.sleep(0.35)
                im = grab_window_pil(disp)
                im.save(raw_dir / f"py_{tab}_{mode}.png")
                py_shots[(tab, mode)] = im

            if mode == "dark":
                for _ in range(12):
                    for tab in ("timer", "stopwatch", "focus", "alarm"):
                        ts = time.monotonic()
                        ask_sock(sock, f"SHOW\t{tab}")
                        tab_lat.append((time.monotonic() - ts) * 1000.0)
                tab_lat.sort()
                py_metrics = {
                    "cold_start_ms": cold_ms,
                    "active_rss_mb": rss,
                    "active_pss_mb": pss,
                    "peak_rss_mb": hwm,
                    "wake_p50_ms": round(statistics.median(tab_lat), 2),
                    "wake_p95_ms": round(tab_lat[int(len(tab_lat) * 0.95)], 2),
                }
            try:
                ask_sock(sock, "QUIT")
            except OSError:
                pass
            proc.wait(timeout=3.0)

        # ---- B. Measure & Capture Rust nfua-clock-rs (Dark + Light) ----
        rs_metrics: dict = {}
        rs_shots: dict[tuple[str, str], Image.Image] = {}
        for mode in ("dark", "light"):
            env, sock = seed_env(disp, tmp / f"rs_{mode}", mode, seed_state=True)
            sock = Path(env["XDG_RUNTIME_DIR"]) / f"rs-{mode}.sock"
            env["NFUA_CLOCK_SOCKET"] = str(sock)
            proc = subprocess.Popen(
                ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--tab", "timer"],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(proc)
            cold_ms = wait_sock(sock, ("PONG",))
            time.sleep(0.35)
            rss, pss, hwm = read_mem_mb(proc.pid)

            tab_lat = []
            for tab in ("timer", "stopwatch", "focus", "alarm"):
                ts = time.monotonic()
                ask_sock(sock, f"SHOW\t{tab}")
                tab_lat.append((time.monotonic() - ts) * 1000.0)
                time.sleep(0.2)
                shot_p = raw_dir / f"rs_{tab}_{mode}.png"
                ask_sock(sock, f"SHOT {shot_p}")
                rs_shots[(tab, mode)] = Image.open(shot_p).convert("RGB")

            if mode == "dark":
                for _ in range(12):
                    for tab in ("timer", "stopwatch", "focus", "alarm"):
                        ts = time.monotonic()
                        ask_sock(sock, f"SHOW\t{tab}")
                        tab_lat.append((time.monotonic() - ts) * 1000.0)
                tab_lat.sort()
                rs_metrics = {
                    "cold_start_ms": cold_ms,
                    "active_rss_mb": rss,
                    "active_pss_mb": pss,
                    "peak_rss_mb": hwm,
                    "wake_p50_ms": round(statistics.median(tab_lat), 2),
                    "wake_p95_ms": round(tab_lat[int(len(tab_lat) * 0.95)], 2),
                }
            try:
                ask_sock(sock, "QUIT")
            except OSError:
                pass
            proc.wait(timeout=3.0)

        # ---- C. Compose Side-by-Side 200% HiDPI Proof PNGs ----
        for tab in ("timer", "stopwatch", "focus", "alarm"):
            compose_side_by_side(
                py_shots[(tab, "dark")],
                rs_shots[(tab, "dark")],
                OUT_DIR / f"compare_clock_{tab}.png",
                f"Python nfua-clock ({tab.title()} — Dark 200%) | {py_metrics['active_rss_mb']} MB RSS",
                f"Rust nfua-clock-rs ({tab.title()} — Dark 200%) | {rs_metrics['active_rss_mb']} MB RSS",
            )
            compose_side_by_side(
                py_shots[(tab, "light")],
                rs_shots[(tab, "light")],
                OUT_DIR / f"compare_clock_{tab}_light.png",
                f"Python nfua-clock ({tab.title()} — Light 200%)",
                f"Rust nfua-clock-rs ({tab.title()} — Light 200%)",
            )

        # ---- D. Automated Live X11 XTest Interaction Proofs ----
        xtest_res = run_xtest_interactions(disp, tmp)

        results = {
            "display": disp,
            "scale": "200% (1280x1120 @ 192 DPI)",
            "python": py_metrics,
            "rust": rs_metrics,
            "speedup": {
                "rss_ratio": round(py_metrics["active_rss_mb"] / max(rs_metrics["active_rss_mb"], 0.1), 2),
                "pss_ratio": round(py_metrics["active_pss_mb"] / max(rs_metrics["active_pss_mb"], 0.1), 2),
                "cold_start_ratio": round(py_metrics["cold_start_ms"] / max(rs_metrics["cold_start_ms"], 0.1), 2),
            },
            "xtest_interactions": xtest_res,
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        for p in procs:
            reap(p)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
