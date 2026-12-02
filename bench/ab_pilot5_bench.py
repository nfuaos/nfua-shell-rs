#!/usr/bin/env python3
"""Reproducible 4-App A/B Benchmark for Pilot #5 on a private hidden Xvfb (:120..:199).

Compares Python reference daemons vs Rust release binaries for:
  1. nfua-cad       vs nfua-cad-rs
  2. nfua-presets   vs nfua-presets-rs
  3. snip           vs nfua-snip-rs (incl. 4K capture Peak VmHWM & post-4K idle RSS drop!)
  4. nfua-clipboard vs nfua-clipboard-rs

Saves raw JSON to bench/out/pilot5/results.json and 200% HiDPI visual comparisons:
  - bench/out/pilot5/compare_cad.png
  - bench/out/pilot5/compare_presets.png
  - bench/out/pilot5/compare_clipboard.png
  - bench/out/pilot5/snip_overlay.png
"""

import ctypes
import json
import os
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw

REPO = Path(__file__).resolve().parent.parent
REF_ROOT = REPO.parent
OUT_DIR = REPO / "bench" / "out" / "pilot5"

PY_CAD = REF_ROOT / "nfua-cad" / "run.py"
PY_PRESETS = REF_ROOT / "nfua-presets" / "run.py"
PY_SNIP = REF_ROOT / "snip" / "snip.py"
PY_CLIP = REF_ROOT / "nfua-clipboard" / "run.py"

RS_CAD = REPO / "target" / "release" / "nfua-cad-rs"
RS_PRESETS = REPO / "target" / "release" / "nfua-presets-rs"
RS_SNIP = REPO / "target" / "release" / "nfua-snip-rs"
RS_CLIP = REPO / "target" / "release" / "nfua-clipboard-rs"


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


class X11Helper:
    def __init__(self, disp: str):
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.xtst = ctypes.CDLL("libXtst.so.6")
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
        self.x11.XCreateSimpleWindow.restype = ctypes.c_ulong
        self.x11.XCreateSimpleWindow.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
            ctypes.c_uint, ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_ulong,
        ]
        self.x11.XMapWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XDestroyWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XStoreName.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_char_p]
        self.x11.XWarpPointer.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong,
            ctypes.c_int, ctypes.c_int, ctypes.c_uint, ctypes.c_uint, ctypes.c_int, ctypes.c_int,
        ]
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XKeysymToKeycode.restype = ctypes.c_uint
        self.xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.x11.XFlush.argtypes = [ctypes.c_void_p]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.x11.XQueryTree.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong,
            ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)), ctypes.POINTER(ctypes.c_uint),
        ]
        self.x11.XFree.argtypes = [ctypes.c_void_p]
        self.x11.XGetWindowAttributes.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(XWindowAttrs)]

        self.dpy = self.x11.XOpenDisplay(disp.encode("ascii"))
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({disp}) failed")
        self.root = self.x11.XDefaultRootWindow(self.dpy)
        self.kc_esc = self.x11.XKeysymToKeycode(self.dpy, 0xFF1B)
        self.bg_wins = []

    def seed_desktop_backdrop(self):
        # Create two vibrant desktop backdrop windows so wheel rim-blending & snip overlay look crisp!
        specs = [
            (0, 0, 3840, 2160, 0x1E2631, "Desktop"),
            (180, 180, 1400, 900, 0x2B4C7E, "NFUA Editor — main.rs"),
            (1720, 260, 1450, 960, 0x3A2D4F, "Terminal — cargo test"),
        ]
        for x, y, w, h, col, title in specs:
            w_id = self.x11.XCreateSimpleWindow(self.dpy, self.root, x, y, w, h, 0, col, col)
            self.x11.XStoreName(self.dpy, w_id, title.encode("utf-8"))
            self.x11.XMapWindow(self.dpy, w_id)
            self.bg_wins.append(w_id)
        self.x11.XWarpPointer(self.dpy, 0, self.root, 0, 0, 0, 0, 1920, 1080)
        self.x11.XSync(self.dpy, 0)

    def send_escape(self):
        self.xtst.XTestFakeKeyEvent(self.dpy, self.kc_esc, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, self.kc_esc, 0, 0)
        self.x11.XFlush(self.dpy)

    def grab_rect_pil(self, x: int, y: int, w: int, h: int) -> Image.Image:
        img = self.x11.XGetImage(self.dpy, self.root, x, y, w, h, 0xFFFFFFFF, 2)
        if not img:
            raise RuntimeError("XGetImage failed")
        try:
            bpl = img.contents.bytes_per_line
            raw = ctypes.string_at(img.contents.data, bpl * h)
            return Image.frombuffer("RGB", (w, h), raw, "raw", "BGRX", bpl, 1).copy()
        finally:
            self.x11.XDestroyImage(img)

    def find_top_viewable_popup(self, min_w: int, max_w: int):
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
                if w in self.bg_wins:
                    continue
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
        for w in self.bg_wins:
            self.x11.XDestroyWindow(self.dpy, w)
        self.x11.XSync(self.dpy, 0)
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
    """Exact 2x box downscale in pure bytes (avoids Pillow 3.14 Image.resize bug)."""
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


def make_env(run_dir: Path, disp: str):
    home = run_dir / "home"
    cfg = run_dir / "config"
    data = run_dir / "data"
    state = run_dir / "state"
    cache = run_dir / "cache"
    runtime = run_dir / "runtime"
    for d in (home, cfg, data, state, cache, runtime):
        d.mkdir(parents=True, exist_ok=True)
    os.chmod(runtime, 0o700)
    shell = cfg / "nfua" / "shell"
    shell.mkdir(parents=True, exist_ok=True)
    (shell / "fonts.json").write_text(json.dumps({"smoothing": "off"}), encoding="utf-8")
    (shell / "theme.json").write_text(json.dumps({"apps": "dark", "shell": "dark", "accent": "#0078d7"}), encoding="utf-8")
    marker = run_dir / "restart_test.log"
    marker.write_text("", encoding="utf-8")
    return {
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
    }, runtime, data


def wait_ping(proc, sock_path: Path, t0: float, err_log: Path, ping_cmd="PING"):
    dl = time.perf_counter() + 15.0
    while time.perf_counter() < dl:
        if proc.poll() is not None:
            raise RuntimeError(f"exited early ({proc.returncode}): {err_log.read_text(errors='replace')[-1000:]}")
        if sock_path.exists():
            try:
                rep = ask_sock(sock_path, ping_cmd, 0.5)
                if rep:
                    return (time.perf_counter() - t0) * 1000.0
            except OSError:
                pass
        time.sleep(0.005)
    raise RuntimeError(f"did not answer {ping_cmd} on {sock_path}")


def stop_proc(proc, sock_path: Path, quit_cmd="QUIT"):
    if proc is None:
        return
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


def summarize_lat(samples):
    s = sorted(samples)
    if not s:
        return {"count": 0, "p50": 0.0, "p95": 0.0, "max": 0.0}
    p50 = statistics.median(s)
    p95 = s[min(len(s) - 1, int(round(0.95 * (len(s) - 1))))]
    return {"count": len(s), "p50": round(p50, 2), "p95": round(p95, 2), "max": round(s[-1], 2)}


def seed_clipboard_history(data_dir: Path):
    cdir = data_dir / "nfua" / "clipboard"
    ddir = cdir / "data"
    ddir.mkdir(parents=True, exist_ok=True)
    os.chmod(cdir, 0o700)
    entries = [
        ("0000000000000001", True, "Привіт Київ — Нотатки є і ї ґ (pinned Ukrainian UTF-8 test)"),
        ("0000000000000002", False, "RUSTFLAGS=\"-D warnings\" cargo build --release --workspace --offline"),
        ("0000000000000003", False, "NFUA OS Pilot #5: XFixes zero-polling clipboard history flyout"),
        ("0000000000000004", False, "https://nfua-os.local/docs/architecture/shm-surface"),
        ("0000000000000005", False, "Широкий екран 3840×2160 @ 200% HiDPI — без жодного розмиття"),
    ]
    items = []
    now = time.time()
    for i, (eid, pinned, text) in enumerate(entries):
        idir = ddir / eid
        idir.mkdir(parents=True, exist_ok=True)
        raw = text.encode("utf-8")
        (idir / "f0").write_bytes(raw)
        items.append({
            "id": eid,
            "time": now - i * 10.0,
            "pinned": pinned,
            "kind": "text",
            "preview": text,
            "formats": [["text/plain", "f0", len(raw)]],
            "files": [],
            "cut": False,
            "w": 0,
            "h": 0,
            "key": f"text:{eid}",
            "size": len(raw),
            "thumb": "",
            "file": "",
        })
    (cdir / "index.json").write_text(json.dumps({"version": 1, "items": items}), encoding="utf-8")


# ---------------------------------------------------------------------------
# Per-App Benchmarks
# ---------------------------------------------------------------------------

def bench_cad(disp: str, x11: X11Helper, tmp_root: Path):
    res = {}
    shots = {}
    for label, argv in [
        ("python", ["python3", str(PY_CAD), "--daemon"]),
        ("rust", [str(RS_CAD), "--daemon"]),
    ]:
        rdir = tmp_root / f"cad_{label}"
        env, runtime, _ = make_env(rdir, disp)
        sock = runtime / f"cad-{label}.sock"
        env["NFUA_CAD_SERVER"] = str(sock)
        env["NFUA_CAD_TEST"] = "1"
        err = rdir / "stderr.log"
        proc = None
        try:
            t0 = time.perf_counter()
            with open(err, "wb") as ef:
                proc = subprocess.Popen(["prlimit", "--core=1:1", "--"] + argv, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=ef)
            cold_ms = wait_ping(proc, sock, t0, err)
            time.sleep(0.35)
            rss0, pss0, _ = read_mem_mb(proc.pid)

            lats = []
            for i in range(10):
                ts = time.perf_counter()
                ask_sock(sock, "SHOW cli", 3.0)
                dt = (time.perf_counter() - ts) * 1000.0
                lats.append(dt)
                if i == 0:
                    time.sleep(0.12)
                    if label == "rust":
                        sp = rdir / "shot.png"
                        ask_sock(sock, f"SHOT {sp}", 3.0)
                        shots[label] = downscale_half(downscale_half(Image.open(sp)))
                    else:
                        shots[label] = downscale_half(downscale_half(x11.grab_rect_pil(0, 0, 3840, 2160)))
                ask_sock(sock, "HIDE", 2.0)
                time.sleep(0.03)
            time.sleep(0.35)
            rss1, pss1, hwm = read_mem_mb(proc.pid)
            res[label] = {
                "cold_start_ms": round(cold_ms, 2),
                "idle_rss_startup_mb": rss0,
                "idle_pss_startup_mb": pss0,
                "idle_rss_after_mb": rss1,
                "idle_pss_after_mb": pss1,
                "peak_hwm_mb": hwm,
                "show_ms": summarize_lat(lats),
            }
        finally:
            stop_proc(proc, sock)
    make_side_by_side(
        shots["python"], shots["rust"],
        "Python nfua-cad (200% HiDPI, 1/4 view)",
        "Rust nfua-cad-rs (200% HiDPI, 1/4 view)",
        OUT_DIR / "compare_cad.png",
    )
    res["rust_binary_kb"] = round(RS_CAD.stat().st_size / 1024.0, 1)
    return res


def bench_presets(disp: str, x11: X11Helper, tmp_root: Path):
    res = {}
    shots = {}
    for label, argv in [
        ("python", ["python3", str(PY_PRESETS), "--daemon"]),
        ("rust", [str(RS_PRESETS), "--daemon"]),
    ]:
        rdir = tmp_root / f"presets_{label}"
        env, runtime, _ = make_env(rdir, disp)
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
            cold_ms = wait_ping(proc, sock, t0, err)
            time.sleep(0.35)
            rss0, pss0, _ = read_mem_mb(proc.pid)

            lats = []
            for i in range(10):
                ts = time.perf_counter()
                ask_sock(sock, "WHEEL", 3.0)
                # Wait until painted
                dl = time.perf_counter() + 2.0
                while time.perf_counter() < dl:
                    st = json.loads(ask_sock(sock, "STATUS", 1.5))
                    w_st = st.get("wheel")
                    if isinstance(w_st, dict) and w_st.get("visible") and (w_st.get("paints", 0) > i):
                        break
                    time.sleep(0.002)
                dt = (time.perf_counter() - ts) * 1000.0
                lats.append(dt)
                if i == 0:
                    time.sleep(0.10)
                    if label == "rust":
                        sp = rdir / "wheel.png"
                        ask_sock(sock, f"SHOT {sp}", 3.0)
                        shots[label] = Image.open(sp).convert("RGB")
                    else:
                        box = x11.find_top_viewable_popup(600, 750) or (1584, 744, 672, 672)
                        shots[label] = x11.grab_rect_pil(*box)
                ask_sock(sock, "CANCEL", 2.0)
                time.sleep(0.03)
            time.sleep(0.35)
            rss1, pss1, hwm = read_mem_mb(proc.pid)
            res[label] = {
                "cold_start_ms": round(cold_ms, 2),
                "idle_rss_startup_mb": rss0,
                "idle_pss_startup_mb": pss0,
                "idle_rss_after_mb": rss1,
                "idle_pss_after_mb": pss1,
                "peak_hwm_mb": hwm,
                "show_ms": summarize_lat(lats),
            }
        finally:
            stop_proc(proc, sock)
    make_side_by_side(
        shots["python"], shots["rust"],
        "Python nfua-presets (672×672, 200% HiDPI)",
        "Rust nfua-presets-rs (672×672, 200% HiDPI)",
        OUT_DIR / "compare_presets.png",
    )
    res["rust_binary_kb"] = round(RS_PRESETS.stat().st_size / 1024.0, 1)
    return res


def bench_snip(disp: str, x11: X11Helper, tmp_root: Path):
    res = {}
    for label, argv in [
        ("python", ["python3", str(PY_SNIP), "--daemon"]),
        ("rust", [str(RS_SNIP), "--daemon"]),
    ]:
        rdir = tmp_root / f"snip_{label}"
        env, runtime, _ = make_env(rdir, disp)
        env["SNIP_DIR"] = str(rdir / "shots")
        env["SNIP_TEST"] = "1"
        sock = runtime / f"snip{disp}.sock"
        err = rdir / "stderr.log"
        proc = None
        try:
            t0 = time.perf_counter()
            with open(err, "wb") as ef:
                proc = subprocess.Popen(["prlimit", "--core=1:1", "--"] + argv, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=ef)
            cold_ms = wait_ping(proc, sock, t0, err)
            time.sleep(0.35)
            rss0, pss0, _ = read_mem_mb(proc.pid)

            # 5 full 4K captures via daemon!
            full_lats = []
            for i in range(5):
                out_f = rdir / f"full_{i}.png"
                tf = time.perf_counter()
                rep = ask_sock(sock, f"full - - {out_f}", 5.0)
                if not rep.startswith("ok "):
                    raise RuntimeError(f"{label} snip full failed: {rep}")
                full_lats.append((time.perf_counter() - tf) * 1000.0)

            # 5 overlay open/cancel cycles!
            ov_lats = []
            for i in range(5):
                to = time.perf_counter()
                rep = ask_sock(sock, "snip shortcut -", 5.0)
                if not rep.startswith("ok"):
                    raise RuntimeError(f"{label} snip overlay failed: {rep}")
                ov_lats.append((time.perf_counter() - to) * 1000.0)
                if i == 0 and label == "rust":
                    sp = rdir / "snip_ov.png"
                    ask_sock(sock, f"shot {sp}", 3.0)
                    downscale_half(downscale_half(Image.open(sp))).save(OUT_DIR / "snip_overlay.png")
                if label == "rust":
                    ask_sock(sock, "cancel", 2.0)
                else:
                    x11.send_escape()
                    dl = time.perf_counter() + 2.0
                    while time.perf_counter() < dl:
                        st = json.loads(ask_sock(sock, "STATUS", 1.5))
                        if not st.get("overlay_open"):
                            break
                        time.sleep(0.01)
                time.sleep(0.04)

            time.sleep(0.5)
            rss1, pss1, hwm = read_mem_mb(proc.pid)
            res[label] = {
                "cold_start_ms": round(cold_ms, 2),
                "idle_rss_startup_mb": rss0,
                "idle_pss_startup_mb": pss0,
                "idle_rss_after_4k_mb": rss1,
                "idle_pss_after_4k_mb": pss1,
                "peak_hwm_mb": hwm,
                "full_4k_ms": summarize_lat(full_lats),
                "show_ms": summarize_lat(ov_lats),
            }
        finally:
            stop_proc(proc, sock)
    res["rust_binary_kb"] = round(RS_SNIP.stat().st_size / 1024.0, 1)
    return res


def bench_clipboard(disp: str, x11: X11Helper, tmp_root: Path):
    res = {}
    shots = {}
    for label, argv in [
        ("python", ["python3", str(PY_CLIP), "--daemon"]),
        ("rust", [str(RS_CLIP), "--daemon"]),
    ]:
        rdir = tmp_root / f"clip_{label}"
        env, runtime, data_dir = make_env(rdir, disp)
        seed_clipboard_history(data_dir)
        sock = runtime / f"clip-{label}.sock"
        env["NFUA_CLIPBOARD_SERVER"] = str(sock)
        env["NFUA_CLIPBOARD_TEST"] = "1"
        err = rdir / "stderr.log"
        proc = None
        try:
            t0 = time.perf_counter()
            with open(err, "wb") as ef:
                proc = subprocess.Popen(["prlimit", "--core=1:1", "--"] + argv, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=ef)
            cold_ms = wait_ping(proc, sock, t0, err)
            time.sleep(0.35)
            rss0, pss0, _ = read_mem_mb(proc.pid)

            lats = []
            for i in range(10):
                ts = time.perf_counter()
                ask_sock(sock, "SHOW", 3.0)
                dl = time.perf_counter() + 2.0
                while time.perf_counter() < dl:
                    st = json.loads(ask_sock(sock, "STATUS", 1.5))
                    if st.get("visible"):
                        break
                    time.sleep(0.002)
                dt = (time.perf_counter() - ts) * 1000.0
                lats.append(dt)
                if i == 0:
                    time.sleep(0.12)
                    if label == "rust":
                        sp = rdir / "clip.png"
                        ask_sock(sock, f"SHOT\t{sp}", 3.0)
                        shots[label] = Image.open(sp).convert("RGB")
                    else:
                        box = x11.find_top_viewable_popup(680, 760) or (3100, 1020, 720, 1040)
                        shots[label] = x11.grab_rect_pil(*box)
                ask_sock(sock, "HIDE", 2.0)
                time.sleep(0.03)
            time.sleep(0.35)
            rss1, pss1, hwm = read_mem_mb(proc.pid)
            res[label] = {
                "cold_start_ms": round(cold_ms, 2),
                "idle_rss_startup_mb": rss0,
                "idle_pss_startup_mb": pss0,
                "idle_rss_after_mb": rss1,
                "idle_pss_after_mb": pss1,
                "peak_hwm_mb": hwm,
                "show_ms": summarize_lat(lats),
            }
        finally:
            stop_proc(proc, sock)
    make_side_by_side(
        shots["python"], shots["rust"],
        "Python nfua-clipboard (720px wide, 200% HiDPI)",
        "Rust nfua-clipboard-rs (720px wide, 200% HiDPI)",
        OUT_DIR / "compare_clipboard.png",
    )
    res["rust_binary_kb"] = round(RS_CLIP.stat().st_size / 1024.0, 1)
    return res


def main():
    for b in (RS_CAD, RS_PRESETS, RS_SNIP, RS_CLIP):
        if not b.exists():
            raise SystemExit(f"Missing release binary: {b}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp_root = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-pilot5-bench-"))
    disp_num = pick_free_display(120, 199)
    disp = f":{disp_num}"
    xvfb = None
    x11 = None
    try:
        print(f"[1/5] Starting private Xvfb {disp} (-noreset, 3840x2160x24) ...")
        xvfb = start_xvfb(disp_num)
        x11 = X11Helper(disp)
        x11.seed_desktop_backdrop()

        print("[2/5] Benchmarking nfua-cad vs nfua-cad-rs ...")
        r_cad = bench_cad(disp, x11, tmp_root)
        print(f"      CAD:       Py RSS {r_cad['python']['idle_rss_after_mb']}MB -> Rs {r_cad['rust']['idle_rss_after_mb']}MB | Cold {r_cad['python']['cold_start_ms']}ms -> {r_cad['rust']['cold_start_ms']}ms")

        print("[3/5] Benchmarking nfua-presets vs nfua-presets-rs ...")
        r_pre = bench_presets(disp, x11, tmp_root)
        print(f"      PRESETS:   Py RSS {r_pre['python']['idle_rss_after_mb']}MB -> Rs {r_pre['rust']['idle_rss_after_mb']}MB | Cold {r_pre['python']['cold_start_ms']}ms -> {r_pre['rust']['cold_start_ms']}ms")

        print("[4/5] Benchmarking snip vs nfua-snip-rs (5x 4K captures + 5x overlays) ...")
        r_snip = bench_snip(disp, x11, tmp_root)
        print(f"      SNIP:      Py RSS {r_snip['python']['idle_rss_after_4k_mb']}MB (Peak {r_snip['python']['peak_hwm_mb']}MB) -> Rs {r_snip['rust']['idle_rss_after_4k_mb']}MB (Peak {r_snip['rust']['peak_hwm_mb']}MB)")

        print("[5/5] Benchmarking nfua-clipboard vs nfua-clipboard-rs ...")
        r_clip = bench_clipboard(disp, x11, tmp_root)
        print(f"      CLIPBOARD: Py RSS {r_clip['python']['idle_rss_after_mb']}MB -> Rs {r_clip['rust']['idle_rss_after_mb']}MB | Cold {r_clip['python']['cold_start_ms']}ms -> {r_clip['rust']['cold_start_ms']}ms")

        py_rss = round(
            r_cad["python"]["idle_rss_after_mb"]
            + r_pre["python"]["idle_rss_after_mb"]
            + r_snip["python"]["idle_rss_after_4k_mb"]
            + r_clip["python"]["idle_rss_after_mb"],
            2,
        )
        rs_rss = round(
            r_cad["rust"]["idle_rss_after_mb"]
            + r_pre["rust"]["idle_rss_after_mb"]
            + r_snip["rust"]["idle_rss_after_4k_mb"]
            + r_clip["rust"]["idle_rss_after_mb"],
            2,
        )
        py_pss = round(
            r_cad["python"]["idle_pss_after_mb"]
            + r_pre["python"]["idle_pss_after_mb"]
            + r_snip["python"]["idle_pss_after_4k_mb"]
            + r_clip["python"]["idle_pss_after_mb"],
            2,
        )
        rs_pss = round(
            r_cad["rust"]["idle_pss_after_mb"]
            + r_pre["rust"]["idle_pss_after_mb"]
            + r_snip["rust"]["idle_pss_after_4k_mb"]
            + r_clip["rust"]["idle_pss_after_mb"],
            2,
        )
        py_cold = round(
            r_cad["python"]["cold_start_ms"]
            + r_pre["python"]["cold_start_ms"]
            + r_snip["python"]["cold_start_ms"]
            + r_clip["python"]["cold_start_ms"],
            2,
        )
        rs_cold = round(
            r_cad["rust"]["cold_start_ms"]
            + r_pre["rust"]["cold_start_ms"]
            + r_snip["rust"]["cold_start_ms"]
            + r_clip["rust"]["cold_start_ms"],
            2,
        )
        total_kb = round(
            r_cad["rust_binary_kb"] + r_pre["rust_binary_kb"] + r_snip["rust_binary_kb"] + r_clip["rust_binary_kb"],
            1,
        )

        summary = {
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "display": disp,
            "apps": {
                "cad": r_cad,
                "presets": r_pre,
                "snip": r_snip,
                "clipboard": r_clip,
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
                "rust_total_binary_kb": total_kb,
            },
            "screenshots": {
                "cad": str(OUT_DIR / "compare_cad.png"),
                "presets": str(OUT_DIR / "compare_presets.png"),
                "clipboard": str(OUT_DIR / "compare_clipboard.png"),
                "snip_overlay": str(OUT_DIR / "snip_overlay.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
        print(
            f"\nCOMBINED 4-APP PILOT #5: "
            f"RSS {py_rss}MB -> {rs_rss}MB ({summary['combined']['rss_reduction_x']}x), "
            f"PSS {py_pss}MB -> {rs_pss}MB ({summary['combined']['pss_reduction_x']}x), "
            f"Cold {py_cold}ms -> {rs_cold}ms ({summary['combined']['cold_speedup_x']}x), "
            f"Binaries {total_kb} KB"
        )
    finally:
        if x11 is not None:
            try:
                x11.close()
            except Exception:
                pass
        stop_xvfb(xvfb)
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    main()
