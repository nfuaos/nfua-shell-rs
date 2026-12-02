#!/usr/bin/env python3
"""Reproducible Pilot #6A A/B Benchmark on private hidden Xvfb (:120..:199) + private dbus-daemon.

Compares Python reference daemons vs Rust release binaries for:
  1. nfua-desktop      vs nfua-desktop-rs (real 4K Midnight Silk wallpaper + R18 hue-shift frame time)
  2. nfua-actioncenter vs nfua-actioncenter-rs (live D-Bus org.freedesktop.Notifications + toasts + panel)

Also captures 200% HiDPI side-by-side comparisons:
  - bench/out/pilot6a/compare_desktop.png
  - bench/out/pilot6a/compare_actioncenter.png
  - bench/out/pilot6a/compare_presets.png (updated with wrapped "2 | Max / smoothness")
  - bench/out/pilot6a/results.json
"""

import ctypes
import json
import os
import shutil
import socket
import statistics
import subprocess
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw

REPO = Path(__file__).resolve().parent.parent
REF_ROOT = REPO.parent
OUT_DIR = REPO / "bench" / "out" / "pilot6a"

WALLPAPER_4K = REF_ROOT / "nfua-backgrounds" / "artwork" / "nfua-midnight-silk-4k.png"
PY_DESKTOP = REF_ROOT / "nfua-desktop" / "desktop.py"
PY_AC = REF_ROOT / "nfua-actioncenter" / "run.py"
PY_PRESETS = REF_ROOT / "nfua-presets" / "run.py"

RS_DESKTOP = REPO / "target" / "release" / "nfua-desktop-rs"
RS_AC = REPO / "target" / "release" / "nfua-actioncenter-rs"
RS_PRESETS = REPO / "target" / "release" / "nfua-presets-rs"


class XImage(ctypes.Structure):
    _fields_ = [
        ("width", ctypes.c_int),
        ("height", ctypes.c_int),
        ("xoffset", ctypes.c_int),
        ("format", ctypes.c_int),
        ("data", ctypes.c_void_p),
        ("byte_order", ctypes.c_int),
        ("bitmap_unit", ctypes.c_int),
        ("bitmap_bit_order", ctypes.c_int),
        ("bitmap_pad", ctypes.c_int),
        ("depth", ctypes.c_int),
        ("bytes_per_line", ctypes.c_int),
        ("bits_per_pixel", ctypes.c_int),
        ("red_mask", ctypes.c_ulong),
        ("green_mask", ctypes.c_ulong),
        ("blue_mask", ctypes.c_ulong),
        ("obdata", ctypes.c_void_p),
    ]


class XWindowAttrs(ctypes.Structure):
    _fields_ = [
        ("x", ctypes.c_int),
        ("y", ctypes.c_int),
        ("width", ctypes.c_int),
        ("height", ctypes.c_int),
        ("border_width", ctypes.c_int),
        ("depth", ctypes.c_int),
        ("visual", ctypes.c_void_p),
        ("root", ctypes.c_ulong),
        ("c_class", ctypes.c_int),
        ("bit_gravity", ctypes.c_int),
        ("win_gravity", ctypes.c_int),
        ("backing_store", ctypes.c_int),
        ("backing_planes", ctypes.c_ulong),
        ("backing_pixel", ctypes.c_ulong),
        ("save_under", ctypes.c_int),
        ("colormap", ctypes.c_ulong),
        ("map_installed", ctypes.c_int),
        ("map_state", ctypes.c_int),
        ("all_event_masks", ctypes.c_long),
        ("your_event_mask", ctypes.c_long),
        ("do_not_propagate_mask", ctypes.c_long),
        ("override_redirect", ctypes.c_int),
        ("screen", ctypes.c_void_p),
    ]


class X11Grabber:
    def __init__(self, disp: str):
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XDefaultRootWindow.restype = ctypes.c_ulong
        self.x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        self.x11.XGetImage.restype = ctypes.POINTER(XImage)
        self.x11.XGetImage.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
            ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_int,
        ]
        self.x11.XDestroyImage.argtypes = [ctypes.POINTER(XImage)]
        self.x11.XQueryTree.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong,
            ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)), ctypes.POINTER(ctypes.c_uint),
        ]
        self.x11.XFree.argtypes = [ctypes.c_void_p]
        self.x11.XGetWindowAttributes.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(XWindowAttrs)]
        self.x11.XWarpPointer.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong,
            ctypes.c_int, ctypes.c_int, ctypes.c_uint, ctypes.c_uint, ctypes.c_int, ctypes.c_int,
        ]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.dpy = self.x11.XOpenDisplay(disp.encode("ascii"))
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({disp}) failed")
        self.root = self.x11.XDefaultRootWindow(self.dpy)
        self.x11.XWarpPointer(self.dpy, 0, self.root, 0, 0, 0, 0, 1920, 1080)
        self.x11.XSync(self.dpy, 0)

    def grab_rect(self, x: int, y: int, w: int, h: int) -> Image.Image:
        img = self.x11.XGetImage(self.dpy, self.root, x, y, w, h, 0xFFFFFFFF, 2)
        if not img:
            raise RuntimeError("XGetImage failed")
        try:
            bpl = img.contents.bytes_per_line
            raw = ctypes.string_at(img.contents.data, bpl * h)
            return Image.frombuffer("RGB", (w, h), raw, "raw", "BGRX", bpl, 1).copy()
        finally:
            self.x11.XDestroyImage(img)

    def find_popup(self, min_w: int, max_w: int):
        r_out = ctypes.c_ulong()
        p_out = ctypes.c_ulong()
        children = ctypes.POINTER(ctypes.c_ulong)()
        n = ctypes.c_uint()
        if not self.x11.XQueryTree(
            self.dpy, self.root, ctypes.byref(r_out), ctypes.byref(p_out),
            ctypes.byref(children), ctypes.byref(n),
        ):
            return None
        found = None
        try:
            for i in range(n.value - 1, -1, -1):
                w = children[i]
                wa = XWindowAttrs()
                if self.x11.XGetWindowAttributes(self.dpy, w, ctypes.byref(wa)):
                    if wa.map_state == 2 and min_w <= wa.width <= max_w:
                        found = (wa.x, wa.y, wa.width, wa.height)
                        break
        finally:
            if children:
                self.x11.XFree(children)
        return found

    def close(self):
        self.x11.XCloseDisplay(self.dpy)


def pick_free_display(lo=120, hi=199):
    for d in range(lo, hi + 1):
        if not os.path.exists(f"/tmp/.X{d}-lock") and not os.path.exists(f"/tmp/.X11-unix/X{d}"):
            return d
    raise RuntimeError(f"No free display in :{lo}..:{hi}")


def start_xvfb(disp_num: int):
    proc = subprocess.Popen(
        [
            "prlimit", "--core=1:1", "--", "Xvfb", f":{disp_num}", "-noreset",
            "-screen", "0", "3840x2160x24", "-nolisten", "tcp",
        ],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    sock = f"/tmp/.X11-unix/X{disp_num}"
    dl = time.perf_counter() + 5.0
    while time.perf_counter() < dl:
        if os.path.exists(sock):
            return proc
        time.sleep(0.02)
    proc.terminate()
    raise RuntimeError(f"Xvfb :{disp_num} failed to start")


def stop_xvfb(proc):
    if proc is None:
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


def start_private_dbus(runtime: Path, home: Path):
    bus_sock = runtime / "session-bus.sock"
    addr = f"unix:path={bus_sock}"
    proc = subprocess.Popen(
        ["dbus-daemon", "--session", "--nofork", "--nopidfile", f"--address={addr}"],
        env={"XDG_RUNTIME_DIR": str(runtime), "HOME": str(home), "PATH": "/usr/bin:/bin"},
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    dl = time.perf_counter() + 4.0
    while time.perf_counter() < dl:
        if bus_sock.exists():
            return proc, addr
        time.sleep(0.02)
    proc.kill()
    raise RuntimeError("private dbus-daemon failed to start")


def stop_proc(proc, sock_path: Path = None, quit_cmd="QUIT"):
    if proc is None:
        return
    if sock_path is not None and sock_path.exists():
        try:
            ask_sock(sock_path, quit_cmd, 1.5)
        except OSError:
            pass
    try:
        proc.wait(timeout=2.5)
    except subprocess.TimeoutExpired:
        proc.terminate()
        try:
            proc.wait(timeout=1.5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=1.0)


def ask_sock(sock_path: Path, line: str, timeout: float = 3.0) -> str:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(timeout)
        s.connect(str(sock_path))
        s.sendall((line + "\n").encode("utf-8"))
        buf = bytearray()
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            buf.extend(chunk)
            if b"\n" in buf:
                break
        return buf.decode("utf-8", "replace").strip()


def read_mem_mb(pid: int):
    rss = hwm = pss = 0
    try:
        with open(f"/proc/{pid}/status", "r", encoding="utf-8", errors="ignore") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    rss = int(line.split()[1])
                elif line.startswith("VmHWM:"):
                    hwm = int(line.split()[1])
        with open(f"/proc/{pid}/smaps_rollup", "r", encoding="utf-8", errors="ignore") as f:
            for line in f:
                if line.startswith("Pss:"):
                    pss = int(line.split()[1])
    except OSError:
        pass
    return round(rss / 1024.0, 2), round(pss / 1024.0, 2), round(hwm / 1024.0, 2)


def downscale_half(im: Image.Image) -> Image.Image:
    im = im.convert("RGB")
    w, h = im.size
    nw, nh = max(1, w // 2), max(1, h // 2)
    raw = im.tobytes()
    out = bytearray(nw * nh * 3)
    stride = w * 3
    for y in range(nh):
        r0 = (y * 2) * stride
        di = y * nw * 3
        for x in range(nw):
            s = r0 + (x * 2) * 3
            out[di] = raw[s]
            out[di + 1] = raw[s + 1]
            out[di + 2] = raw[s + 2]
            di += 3
    return Image.frombytes("RGB", (nw, nh), bytes(out))


def make_side_by_side(py_img: Image.Image, rs_img: Image.Image, title_l: str, title_r: str, out_path: Path):
    pad = 16
    hdr = 34
    w = py_img.width + rs_img.width + pad * 3
    h = max(py_img.height, rs_img.height) + hdr + pad * 2
    canvas = Image.new("RGB", (w, h), (18, 18, 22))
    draw = ImageDraw.Draw(canvas)
    draw.text((pad, 10), title_l, fill=(235, 235, 240))
    draw.text((pad * 2 + py_img.width, 10), title_r, fill=(140, 230, 175))
    canvas.paste(py_img, (pad, hdr + pad // 2))
    canvas.paste(rs_img, (pad * 2 + py_img.width, hdr + pad // 2))
    out_path.parent.mkdir(parents=True, exist_ok=True)
    canvas.save(out_path)


def make_env(run_dir: Path, disp: str, dbus_addr: str = ""):
    home = run_dir / "home"
    cfg = run_dir / "config"
    data = run_dir / "data"
    state = run_dir / "state"
    cache = run_dir / "cache"
    runtime = run_dir / "runtime"
    for d in (home, cfg, data, state, cache, runtime):
        d.mkdir(parents=True, exist_ok=True)
    os.chmod(runtime, 0o700)
    (home / "Desktop").mkdir(parents=True, exist_ok=True)
    shell = cfg / "nfua" / "shell"
    shell.mkdir(parents=True, exist_ok=True)
    (shell / "fonts.json").write_text(json.dumps({"smoothing": "off"}), encoding="utf-8")
    (shell / "theme.json").write_text(json.dumps({"apps": "dark", "shell": "dark", "accent": "#0078d7"}), encoding="utf-8")
    marker = run_dir / "restart_test.log"
    marker.write_text("", encoding="utf-8")
    env = {
        "PATH": "/usr/bin:/bin",
        "DISPLAY": disp,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(data),
        "XDG_STATE_HOME": str(state),
        "XDG_CACHE_HOME": str(cache),
        "XDG_RUNTIME_DIR": str(runtime),
        "QT_SCALE_FACTOR": "2",
        "GDK_SCALE": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "NFUA_COMMON_HIDDEN": "1",
        "NFUA_COMMON_RESTART_TEST": str(marker),
        "LANG": "en_US.UTF-8",
    }
    if dbus_addr:
        env["DBUS_SESSION_BUS_ADDRESS"] = dbus_addr
    return env, home, cfg, runtime


def summarize_lat(samples):
    s = sorted(samples)
    if not s:
        return {"count": 0, "p50": 0.0, "p95": 0.0, "max": 0.0}
    p50 = statistics.median(s)
    p95 = s[min(len(s) - 1, int(round(0.95 * (len(s) - 1))))]
    return {"count": len(s), "p50": round(p50, 2), "p95": round(p95, 2), "max": round(s[-1], 2)}


def wait_ping(proc, sock_path: Path, t0: float, err_log: Path, ping_cmd="PING"):
    dl = time.perf_counter() + 20.0
    while time.perf_counter() < dl:
        if proc.poll() is not None:
            raise RuntimeError(f"exited early ({proc.returncode}): {err_log.read_text(errors='replace')[-1500:]}")
        if sock_path.exists():
            try:
                rep = ask_sock(sock_path, ping_cmd, 0.5)
                if rep:
                    return (time.perf_counter() - t0) * 1000.0
            except OSError:
                pass
        time.sleep(0.01)
    raise RuntimeError(f"did not answer {ping_cmd} on {sock_path}")


# ---------------------------------------------------------------------------
# 1. Desktop Benchmark (4K Midnight Silk Wallpaper + R18 Hue-Shift)
# ---------------------------------------------------------------------------

def bench_desktop(disp: str, grabber: X11Grabber, tmp_root: Path):
    res = {}
    shots = {}
    for label, argv in [
        ("python", ["python3", str(PY_DESKTOP)]),
        ("rust", [str(RS_DESKTOP), "--daemon"]),
    ]:
        rdir = tmp_root / f"desk_{label}"
        env, home, cfg, runtime = make_env(rdir, disp)
        # Seed Desktop files (Latin + Ukrainian + launcher)
        desk = home / "Desktop"
        (desk / "Projects").mkdir(exist_ok=True)
        (desk / "Нотатки є і ї ґ.txt").write_text("Привіт Київ\n", encoding="utf-8")
        (desk / "README.md").write_text("# NFUA OS\n", encoding="utf-8")
        (desk / "Studio.desktop").write_text(
            "[Desktop Entry]\nType=Application\nName=NFUA Studio\nExec=true\n",
            encoding="utf-8",
        )
        dcfg_dir = cfg / "nfua" / "desktop"
        dcfg_dir.mkdir(parents=True, exist_ok=True)
        (dcfg_dir / "config.json").write_text(
            json.dumps({
                "wallpaper": {"image": str(WALLPAPER_4K), "style": "fill", "color": "#000000", "mode": "picture"},
                "show_icons": True,
                "icon_size": 48,
                "special": {"pc": True, "home": True, "trash": True},
                "wallpaper_hue_shift": "off",
            }),
            encoding="utf-8",
        )
        sock = runtime / f"desk-{label}.sock"
        env["NFUA_DESKTOP_SERVER"] = str(sock)
        env["NFUA_DESKTOP_CONFIG_DIR"] = str(dcfg_dir)
        env["NFUA_DESKTOP_LOG"] = "-"
        env["NFUA_DESKTOP_TEST"] = "1"
        err = rdir / "stderr.log"
        proc = None
        try:
            t0 = time.perf_counter()
            with open(err, "wb") as ef:
                proc = subprocess.Popen(
                    ["prlimit", "--core=1:1", "--"] + argv,
                    env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=ef,
                )
            cold_ms = wait_ping(proc, sock, t0, err)
            time.sleep(0.8)
            rss, pss, hwm = read_mem_mb(proc.pid)

            if label == "rust":
                sp = rdir / "desk.png"
                ask_sock(sock, f"shot {sp}", 4.0)
                shots[label] = downscale_half(downscale_half(Image.open(sp)))
                # Benchmark 10 real 4K R18 hue-shift frames!
                hue_samples = []
                bbox_px = full_px = 0
                for _ in range(10):
                    hb = json.loads(ask_sock(sock, "hue-bench", 4.0))
                    hue_samples.append(hb["frame_ms"])
                    bbox_px = hb["bbox_pixels"]
                    full_px = hb["full_pixels"]
                time.sleep(0.3)
                rss_hue, pss_hue, hwm_hue = read_mem_mb(proc.pid)
                res[label] = {
                    "cold_start_ms": round(cold_ms, 2),
                    "idle_rss_mb": rss,
                    "idle_pss_mb": pss,
                    "peak_hwm_mb": hwm,
                    "hue_shift_4k_ms": summarize_lat(hue_samples),
                    "hue_bbox_ratio": round(bbox_px / max(full_px, 1), 3),
                    "rss_with_hue_cache_mb": rss_hue,
                    "pss_with_hue_cache_mb": pss_hue,
                    "peak_hwm_with_hue_mb": hwm_hue,
                }
            else:
                shots[label] = downscale_half(downscale_half(grabber.grab_rect(0, 0, 3840, 2160)))
                res[label] = {
                    "cold_start_ms": round(cold_ms, 2),
                    "idle_rss_mb": rss,
                    "idle_pss_mb": pss,
                    "peak_hwm_mb": hwm,
                }
        finally:
            stop_proc(proc, sock, quit_cmd="quit")

    make_side_by_side(
        shots["python"], shots["rust"],
        "Python nfua-desktop (4K Midnight Silk, 1/4 view)",
        "Rust nfua-desktop-rs (4K Midnight Silk, 1/4 view)",
        OUT_DIR / "compare_desktop.png",
    )
    res["rust_binary_kb"] = round(RS_DESKTOP.stat().st_size / 1024.0, 1)
    return res


# ---------------------------------------------------------------------------
# 2. Action Center Benchmark (Private D-Bus Notify + Toasts + Panel)
# ---------------------------------------------------------------------------

def send_dbus_notify(dbus_addr: str, app: str, summary: str, body: str, urgency: int = 1):
    cmd = [
        "gdbus", "call", "--session",
        "--dest", "org.freedesktop.Notifications",
        "--object-path", "/org/freedesktop/Notifications",
        "--method", "org.freedesktop.Notifications.Notify",
        app, "0", "", summary, body, "[]", f"{{'urgency': <byte {urgency}>}}", "5000",
    ]
    subprocess.run(
        cmd,
        env={"DBUS_SESSION_BUS_ADDRESS": dbus_addr, "PATH": "/usr/bin:/bin"},
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=True,
        timeout=3.0,
    )


def bench_actioncenter(disp: str, grabber: X11Grabber, tmp_root: Path):
    res = {}
    shots = {}
    for label, argv in [
        ("python", ["python3", str(PY_AC), "--daemon"]),
        ("rust", [str(RS_AC), "--daemon"]),
    ]:
        rdir = tmp_root / f"ac_{label}"
        bus_runtime = rdir / "bus_rt"
        bus_home = rdir / "bus_home"
        bus_runtime.mkdir(parents=True, exist_ok=True)
        bus_home.mkdir(parents=True, exist_ok=True)
        os.chmod(bus_runtime, 0o700)
        dbus_proc, dbus_addr = start_private_dbus(bus_runtime, bus_home)

        env, home, cfg, runtime = make_env(rdir, disp, dbus_addr=dbus_addr)
        sock = runtime / f"ac-{label}.sock"
        ac_cfg_dir = cfg / "nfua" / "actioncenter"
        ac_data_dir = rdir / "ac_data"
        ac_cfg_dir.mkdir(parents=True, exist_ok=True)
        ac_data_dir.mkdir(parents=True, exist_ok=True)
        env["NFUA_AC_SERVER"] = str(sock)
        env["NFUA_AC_CONFIG"] = str(ac_cfg_dir / "config.json")
        env["NFUA_AC_DATA"] = str(ac_data_dir)
        env["NFUA_AC_TEST"] = "1"
        err = rdir / "stderr.log"
        proc = None
        try:
            t0 = time.perf_counter()
            with open(err, "wb") as ef:
                proc = subprocess.Popen(
                    ["prlimit", "--core=1:1", "--"] + argv,
                    env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=ef,
                )
            cold_ms = wait_ping(proc, sock, t0, err)
            # Wait until org.freedesktop.Notifications is registered on private D-Bus
            dl = time.perf_counter() + 8.0
            while time.perf_counter() < dl:
                cp = subprocess.run(
                    [
                        "gdbus", "call", "--session",
                        "--dest", "org.freedesktop.Notifications",
                        "--object-path", "/org/freedesktop/Notifications",
                        "--method", "org.freedesktop.Notifications.GetServerInformation",
                    ],
                    env={"DBUS_SESSION_BUS_ADDRESS": dbus_addr, "PATH": "/usr/bin:/bin"},
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                if cp.returncode == 0:
                    break
                time.sleep(0.03)
            time.sleep(0.35)
            rss0, pss0, _ = read_mem_mb(proc.pid)

            # 5 real D-Bus Notify calls (incl. Ukrainian Cyrillic + critical alert)
            notifs = [
                ("NFUA System", "Привіт Київ — Оновлення завершено", "Усі 15 сервісів працюють бездоганно є і ї ґ", 1),
                ("Cargo Build", "Release build succeeded", "nfua-desktop-rs (920 KB) + nfua-actioncenter-rs (1.6 MB)", 1),
                ("Security", "Firewall status", "Private profile active on workstation", 2),
                ("Downloads", "Backup verified", "Nightly snapshot integrity check passed", 1),
                ("Calendar", "Standup in 10 minutes", "Architecture review — Pilot #6B planning", 1),
            ]
            notify_lats = []
            for app, summ, body, urg in notifs:
                tn = time.perf_counter()
                send_dbus_notify(dbus_addr, app, summ, body, urg)
                notify_lats.append((time.perf_counter() - tn) * 1000.0)
                time.sleep(0.05)

            # 10 Panel SHOW / HIDE cycles
            open_lats = []
            for i in range(10):
                ts = time.perf_counter()
                ask_sock(sock, "SHOW", 3.0)
                dl = time.perf_counter() + 2.0
                while time.perf_counter() < dl:
                    st = json.loads(ask_sock(sock, "STATUS", 1.5))
                    if st.get("visible"):
                        break
                    time.sleep(0.002)
                open_lats.append((time.perf_counter() - ts) * 1000.0)
                if i == 0:
                    time.sleep(0.15)
                    if label == "rust":
                        sp = rdir / "ac.png"
                        ask_sock(sock, f"SHOT {sp}", 3.0)
                        shots[label] = downscale_half(Image.open(sp))
                    else:
                        box = grabber.find_popup(760, 820) or (3048, 0, 792, 2080)
                        shots[label] = downscale_half(grabber.grab_rect(*box))
                ask_sock(sock, "HIDE", 2.0)
                time.sleep(0.03)

            time.sleep(0.4)
            rss1, pss1, hwm = read_mem_mb(proc.pid)
            res[label] = {
                "cold_start_ms": round(cold_ms, 2),
                "idle_rss_startup_mb": rss0,
                "idle_pss_startup_mb": pss0,
                "idle_rss_after_mb": rss1,
                "idle_pss_after_mb": pss1,
                "peak_hwm_mb": hwm,
                "dbus_notify_ms": summarize_lat(notify_lats),
                "panel_open_ms": summarize_lat(open_lats),
            }
        finally:
            stop_proc(proc, sock, quit_cmd="QUIT")
            stop_proc(dbus_proc)

    make_side_by_side(
        shots["python"], shots["rust"],
        "Python nfua-actioncenter (200% HiDPI, 1/2 view)",
        "Rust nfua-actioncenter-rs (200% HiDPI, 1/2 view)",
        OUT_DIR / "compare_actioncenter.png",
    )
    res["rust_binary_kb"] = round(RS_AC.stat().st_size / 1024.0, 1)
    return res


def refresh_presets_shot(disp: str, grabber: X11Grabber, tmp_root: Path):
    shots = {}
    for label, argv in [
        ("python", ["python3", str(PY_PRESETS), "--daemon"]),
        ("rust", [str(RS_PRESETS), "--daemon"]),
    ]:
        rdir = tmp_root / f"presets_wrap_{label}"
        env, _, _, runtime = make_env(rdir, disp)
        sock = runtime / f"nfua-presets-{os.getuid()}.sock"
        if label == "rust":
            env["NFUA_PRESETS_SERVER"] = str(sock)
            env["NFUA_PRESETS_TEST"] = "1"
        env["NFUA_PRESETS_IN_UNIT"] = "1"
        err = rdir / "stderr.log"
        proc = None
        try:
            t0 = time.perf_counter()
            with open(err, "wb") as ef:
                proc = subprocess.Popen(["prlimit", "--core=1:1", "--"] + argv, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=ef)
            wait_ping(proc, sock, t0, err)
            ask_sock(sock, "WHEEL", 3.0)
            time.sleep(0.15)
            if label == "rust":
                sp = rdir / "w.png"
                ask_sock(sock, f"SHOT {sp}", 3.0)
                shots[label] = Image.open(sp).convert("RGB")
            else:
                box = grabber.find_popup(600, 750) or (1584, 744, 672, 672)
                shots[label] = grabber.grab_rect(*box)
            ask_sock(sock, "CANCEL", 2.0)
        finally:
            stop_proc(proc, sock)
    make_side_by_side(
        shots["python"], shots["rust"],
        "Python nfua-presets (672×672, 200% HiDPI)",
        "Rust nfua-presets-rs (672×672, wrapped title)",
        OUT_DIR / "compare_presets.png",
    )
    shutil.copy2(OUT_DIR / "compare_presets.png", REPO / "bench" / "out" / "pilot5" / "compare_presets.png")


def main():
    for b in (RS_DESKTOP, RS_AC, RS_PRESETS, WALLPAPER_4K):
        if not b.exists():
            raise SystemExit(f"Missing required artifact: {b}")
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp_root = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-pilot6a-"))
    disp_num = pick_free_display(120, 199)
    disp = f":{disp_num}"
    xvfb = None
    grabber = None
    try:
        print(f"[1/4] Starting private Xvfb {disp} (-noreset, 3840x2160x24) ...")
        xvfb = start_xvfb(disp_num)
        grabber = X11Grabber(disp)

        print("[2/4] Benchmarking nfua-desktop vs nfua-desktop-rs (4K Midnight Silk + R18 hue-shift) ...")
        r_desk = bench_desktop(disp, grabber, tmp_root)
        print(
            f"      DESKTOP: Py RSS {r_desk['python']['idle_rss_mb']}MB / PSS {r_desk['python']['idle_pss_mb']}MB -> "
            f"Rs RSS {r_desk['rust']['idle_rss_mb']}MB / PSS {r_desk['rust']['idle_pss_mb']}MB | "
            f"R18 4K hue frame p50={r_desk['rust']['hue_shift_4k_ms']['p50']}ms"
        )

        print("[3/4] Benchmarking nfua-actioncenter vs nfua-actioncenter-rs (private D-Bus Notify + Panel) ...")
        r_ac = bench_actioncenter(disp, grabber, tmp_root)
        print(
            f"      AC:      Py RSS {r_ac['python']['idle_rss_after_mb']}MB / PSS {r_ac['python']['idle_pss_after_mb']}MB -> "
            f"Rs RSS {r_ac['rust']['idle_rss_after_mb']}MB / PSS {r_ac['rust']['idle_pss_after_mb']}MB | "
            f"Panel p50={r_ac['rust']['panel_open_ms']['p50']}ms"
        )

        print("[4/4] Refreshing compare_presets.png (wrapped '2 | Max / smoothness') ...")
        refresh_presets_shot(disp, grabber, tmp_root)

        py_rss = round(r_desk["python"]["idle_rss_mb"] + r_ac["python"]["idle_rss_after_mb"], 2)
        rs_rss = round(r_desk["rust"]["idle_rss_mb"] + r_ac["rust"]["idle_rss_after_mb"], 2)
        py_pss = round(r_desk["python"]["idle_pss_mb"] + r_ac["python"]["idle_pss_after_mb"], 2)
        rs_pss = round(r_desk["rust"]["idle_pss_mb"] + r_ac["rust"]["idle_pss_after_mb"], 2)
        py_cold = round(r_desk["python"]["cold_start_ms"] + r_ac["python"]["cold_start_ms"], 2)
        rs_cold = round(r_desk["rust"]["cold_start_ms"] + r_ac["rust"]["cold_start_ms"], 2)

        summary = {
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "display": disp,
            "wallpaper": str(WALLPAPER_4K),
            "apps": {
                "desktop": r_desk,
                "actioncenter": r_ac,
            },
            "combined": {
                "python_idle_rss_mb": py_rss,
                "rust_idle_rss_mb": rs_rss,
                "rss_reduction_x": round(py_rss / max(rs_rss, 0.01), 2),
                "python_idle_pss_mb": py_pss,
                "rust_idle_pss_mb": rs_pss,
                "pss_reduction_x": round(py_pss / max(rs_pss, 0.01), 2),
                "python_cold_ms": py_cold,
                "rust_cold_ms": rs_cold,
                "cold_speedup_x": round(py_cold / max(rs_cold, 0.01), 2),
                "rust_total_binary_kb": round(r_desk["rust_binary_kb"] + r_ac["rust_binary_kb"], 1),
            },
            "screenshots": {
                "desktop": str(OUT_DIR / "compare_desktop.png"),
                "actioncenter": str(OUT_DIR / "compare_actioncenter.png"),
                "presets": str(OUT_DIR / "compare_presets.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
        print(
            f"\nCOMBINED PILOT #6A (Desktop + Action Center): "
            f"RSS {py_rss}MB -> {rs_rss}MB ({summary['combined']['rss_reduction_x']}x), "
            f"PSS {py_pss}MB -> {rs_pss}MB ({summary['combined']['pss_reduction_x']}x), "
            f"Cold {py_cold}ms -> {rs_cold}ms ({summary['combined']['cold_speedup_x']}x)"
        )
    finally:
        if grabber is not None:
            try:
                grabber.close()
            except Exception:
                pass
        stop_xvfb(xvfb)
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    main()
