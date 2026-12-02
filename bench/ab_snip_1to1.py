#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + wake-to-paint + live xtest benchmark:
Python/PyQt6 `snip.py` (left) vs Rust `nfua-snip-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :265..:269 with prlimit --core=1:1.
Never touches :0 or ~/Desktop/Screenshots.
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
RUST_BIN = ROOT / "target/release/nfua-snip-rs"
PY_SNIP = ROOT.parent / "snip/snip.py"
OUT_DIR = ROOT / "bench/out/snip_1to1"

BG_SCRIPT = r"""
import sys
from PyQt6.QtWidgets import QApplication, QWidget
from PyQt6.QtGui import QPainter, QColor, QLinearGradient, QFont
from PyQt6.QtCore import Qt, QRect

class Bg(QWidget):
    def __init__(self):
        super().__init__(None, Qt.WindowType.FramelessWindowHint)
        self.setGeometry(0, 0, 1920, 1080)
    def paintEvent(self, e):
        p = QPainter(self)
        g = QLinearGradient(0, 0, 1920, 1080)
        g.setColorAt(0, QColor("#1e3a5f"))
        g.setColorAt(0.5, QColor("#2a528a"))
        g.setColorAt(1, QColor("#182848"))
        p.fillRect(self.rect(), g)
        p.fillRect(QRect(260, 180, 740, 480), QColor("#242428"))
        p.fillRect(QRect(260, 180, 740, 32), QColor("#1b1b1f"))
        p.setPen(QColor("#ffffff"))
        p.setFont(QFont("Arial", 10))
        p.drawText(276, 201, "NFUA Document Preview")
        p.fillRect(QRect(300, 240, 180, 120), QColor("#e81123"))
        p.fillRect(QRect(500, 240, 180, 120), QColor("#16c60c"))
        p.fillRect(QRect(700, 240, 180, 120), QColor("#0078d7"))
        p.fillRect(QRect(300, 390, 580, 220), QColor("#f3f3f3"))
        p.setPen(QColor("#111111"))
        p.setFont(QFont("Arial", 16))
        p.drawText(330, 460, "Hello NFUA OS 200% HiDPI")
        p.drawText(330, 510, "Crisp pixel-perfect screenshot test")

app = QApplication(sys.argv)
w = Bg()
w.show()
sys.exit(app.exec())
"""


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    rss_kb = hwm_kb = pss_kb = 0.0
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
    for d in range(265, 270):
        if Path(f"/tmp/.X{d}-lock").exists() or Path(f"/tmp/.X11-unix/X{d}").exists():
            continue
        p = subprocess.Popen(
            [
                "prlimit",
                "--core=1:1",
                "Xvfb",
                f":{d}",
                "-screen",
                "0",
                "3840x2160x24",
                "-dpi",
                "96",
                "-noreset",
                "-nolisten",
                "tcp",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 3.0
        while time.monotonic() < dl:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.02)
        p.kill()
        p.wait()
    raise RuntimeError("No free Xvfb display in :265..:269")


def make_env(display: str, tmp: Path, theme: str = "dark") -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    shots = tmp / "shots"
    for p in (cfg / "nfua/shell", cfg / "snip", rt, shots):
        p.mkdir(parents=True, exist_ok=True)
    os.chmod(rt, 0o700)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCALE_FACTOR": "2",
        "QT_QPA_PLATFORM": "xcb",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "SNIP_DIR": str(shots),
        "SNIP_CONFIG": str(cfg / "snip/settings.json"),
        "SNIP_TEST": "1",
        "SNIP_LOCKED": "0",
    }


def ask_sock(sock_path: Path, cmd: str, timeout: float = 5.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(4096)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def wait_sock(sock_path: Path, timeout: float = 8.0) -> float:
    t0 = time.perf_counter()
    dl = time.monotonic() + timeout
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING", timeout=1.0) == "PONG":
                    return round((time.perf_counter() - t0) * 1000.0, 2)
            except OSError:
                pass
        time.sleep(0.01)
    raise TimeoutError(f"Socket never became ready: {sock_path}")


def grab_root(display: str, out_png: Path) -> None:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); pm = app.primaryScreen().grabWindow(0); pm.save(sys.argv[1])",
            str(out_png),
        ],
        env={"PATH": os.environ["PATH"], "DISPLAY": display, "QT_QPA_PLATFORM": "xcb"},
        check=True,
    )


def xtest_ops(display: str, ops: list[tuple]) -> None:
    x11 = ctypes.CDLL("libX11.so.6")
    xtst = ctypes.CDLL("libXtst.so.6")
    x11.XOpenDisplay.restype = ctypes.c_void_p
    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
    x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
    x11.XKeysymToKeycode.restype = ctypes.c_uint
    x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
    xtst.XTestFakeMotionEvent.argtypes = [
        ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong
    ]
    xtst.XTestFakeButtonEvent.argtypes = [
        ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong
    ]
    xtst.XTestFakeKeyEvent.argtypes = [
        ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong
    ]
    d = x11.XOpenDisplay(display.encode())
    assert d, f"XOpenDisplay({display}) failed"
    try:
        for op in ops:
            k = op[0]
            if k == "move":
                xtst.XTestFakeMotionEvent(d, -1, int(op[1]), int(op[2]), 0)
            elif k == "down":
                xtst.XTestFakeButtonEvent(d, int(op[1]), 1, 0)
            elif k == "up":
                xtst.XTestFakeButtonEvent(d, int(op[1]), 0, 0)
            elif k == "key":
                kc = x11.XKeysymToKeycode(d, int(op[1]))
                xtst.XTestFakeKeyEvent(d, kc, 1, 0)
                x11.XSync(d, 0)
                time.sleep(0.06)
                xtst.XTestFakeKeyEvent(d, kc, 0, 0)
            elif k == "sleep":
                time.sleep(float(op[1]))
            x11.XSync(d, 0)
    finally:
        x11.XCloseDisplay(d)


def reap(proc: subprocess.Popen | None) -> None:
    if proc is None:
        return
    if proc.poll() is None:
        try:
            proc.terminate()
            proc.wait(timeout=2.0)
        except Exception:
            try:
                proc.kill()
                proc.wait(timeout=1.0)
            except Exception:
                pass


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * p))))
    return round(s[idx], 2)


def load_font(sz: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    for path in (
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ):
        if Path(path).exists():
            try:
                return ImageFont.truetype(path, sz)
            except OSError:
                pass
    return ImageFont.load_default()


def compose_pair(
    left_im: Image.Image,
    right_im: Image.Image,
    out_path: Path,
    left_lbl: str,
    right_lbl: str,
    scale_down: float = 0.5,
) -> None:
    if scale_down < 0.999:
        lw = max(1, int(round(left_im.width * scale_down)))
        lh = max(1, int(round(left_im.height * scale_down)))
        rw = max(1, int(round(right_im.width * scale_down)))
        rh = max(1, int(round(right_im.height * scale_down)))
        left_im = left_im.resize((lw, lh), Image.Resampling.LANCZOS)
        right_im = right_im.resize((rw, rh), Image.Resampling.LANCZOS)
    pad = 24
    hdr = 52
    tw = left_im.width + right_im.width + pad * 3
    th = max(left_im.height, right_im.height) + hdr + pad * 2
    canvas = Image.new("RGB", (tw, th), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    font = load_font(22)
    draw.text((pad, 14), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + left_im.width, 14), right_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(left_im, (pad, hdr))
    canvas.paste(right_im, (pad * 2 + left_im.width, hdr))
    canvas.save(out_path)


def compose_grid_2x2(
    top_l: Image.Image,
    top_r: Image.Image,
    bot_l: Image.Image,
    bot_r: Image.Image,
    out_path: Path,
    lbl_tl: str,
    lbl_tr: str,
    lbl_bl: str,
    lbl_br: str,
) -> None:
    def shrink(im: Image.Image) -> Image.Image:
        return im.resize((im.width // 2, im.height // 2), Image.Resampling.LANCZOS)

    tl, tr, bl, br = shrink(top_l), shrink(top_r), shrink(bot_l), shrink(bot_r)
    pad = 20
    hdr = 44
    col_w = max(tl.width, bl.width)
    row1_h = max(tl.height, tr.height)
    row2_h = max(bl.height, br.height)
    tw = col_w * 2 + pad * 3
    th = hdr + row1_h + pad + hdr + row2_h + pad * 2
    canvas = Image.new("RGB", (tw, th), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    font = load_font(22)
    draw.text((pad, 10), lbl_tl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + col_w, 10), lbl_tr, fill=(90, 210, 255), font=font)
    canvas.paste(tl, (pad, hdr))
    canvas.paste(tr, (pad * 2 + col_w, hdr))
    y2 = hdr + row1_h + pad
    draw.text((pad, y2 + 10), lbl_bl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + col_w, y2 + 10), lbl_br, fill=(90, 210, 255), font=font)
    canvas.paste(bl, (pad, y2 + hdr))
    canvas.paste(br, (pad * 2 + col_w, y2 + hdr))
    canvas.save(out_path)


def crop_box(im: Image.Image, box: tuple[int, int, int, int]) -> Image.Image:
    x0, y0, x1, y1 = box
    return im.crop((max(0, x0), max(0, y0), min(im.width, x1), min(im.height, y1)))


def bench_impl(
    name: str,
    cmd_daemon: list[str],
    cmd_cli: list[str],
    disp: str,
    tmp: Path,
    raw_dir: Path,
) -> dict:
    env = make_env(disp, tmp / name, "dark")
    theme_file = Path(env["XDG_CONFIG_HOME"]) / "nfua/shell/theme.json"
    sock = Path(env["XDG_RUNTIME_DIR"]) / f"snip{disp}.sock"

    t0 = time.perf_counter()
    proc = subprocess.Popen(
        ["prlimit", "--core=1:1", *cmd_daemon],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        cold_ms = wait_sock(sock, timeout=10.0)
        time.sleep(0.25)
        idle_before = read_mem_mb(proc.pid)

        # Wake-to-paint latency over 7 cycles
        wake_ms: list[float] = []
        for _ in range(7):
            t_open = time.perf_counter()
            rep = ask_sock(sock, "snip bench -", timeout=5.0)
            dt = round((time.perf_counter() - t_open) * 1000.0, 2)
            assert rep.startswith("ok"), f"{name} snip failed: {rep}"
            wake_ms.append(dt)
            xtest_ops(disp, [("key", 0xFF1B), ("sleep", 0.08)])

        # Full 4K --full --output latency (3 runs)
        full_ms: list[float] = []
        for i in range(3):
            out_p = tmp / f"{name}_full_{i}.png"
            t_f = time.perf_counter()
            r = subprocess.run(
                ["prlimit", "--core=1:1", *cmd_cli, "--full", "--output", str(out_p)],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            full_ms.append(round((time.perf_counter() - t_f) * 1000.0, 2))
            assert out_p.exists() and out_p.stat().st_size > 1000, r.stderr

        # Visual Capture 1: Idle overlay
        assert ask_sock(sock, "snip bench -").startswith("ok")
        time.sleep(0.12)
        grab_root(disp, raw_dir / f"{name}_01_idle.png")

        # Visual Capture 2: Live Region drag (600,480 -> 1640,1220)
        xtest_ops(disp, [("move", 600, 480), ("down", 1), ("sleep", 0.06), ("move", 1640, 1220), ("sleep", 0.12)])
        grab_root(disp, raw_dir / f"{name}_02_drag.png")
        # Release drag to prove real capture & PNG save!
        xtest_ops(disp, [("up", 1), ("sleep", 0.25)])
        shots_saved = list(Path(env["SNIP_DIR"]).glob("Snip_*.png"))
        assert len(shots_saved) >= 1, f"{name} drag capture did not save PNG"
        cap_im = Image.open(shots_saved[0])
        cap_dims = (cap_im.width, cap_im.height)

        # Visual Capture 3: Zoomed 11x11 color picker
        assert ask_sock(sock, "pickcolor bench -").startswith("ok")
        xtest_ops(disp, [("move", 760, 580), ("sleep", 0.12)])
        grab_root(disp, raw_dir / f"{name}_03_color.png")
        xtest_ops(disp, [("key", 0xFF1B), ("sleep", 0.12)])

        # Visual Capture 4: Marker Editor (Dark + live Light switch)
        assert ask_sock(sock, "snip bench -").startswith("ok")
        time.sleep(0.1)
        xtest_ops(
            disp,
            [("move", 600, 480), ("down", 3), ("sleep", 0.06), ("move", 1500, 1080), ("sleep", 0.08), ("up", 3), ("sleep", 0.3)],
        )
        grab_root(disp, raw_dir / f"{name}_04_editor_dark.png")
        theme_file.write_text(json.dumps({"shell": "light", "apps": "light", "accent": "#0078d7"}))
        time.sleep(0.35)
        grab_root(disp, raw_dir / f"{name}_05_editor_light.png")
        xtest_ops(disp, [("key", 0xFF1B), ("sleep", 0.18)])

        # Visual Capture 5: PostCaptureBar (Dark)
        theme_file.write_text(json.dumps({"shell": "dark", "apps": "dark", "accent": "#0078d7"}))
        time.sleep(0.2)
        assert ask_sock(sock, "snipbar bench -").startswith("ok")
        time.sleep(0.1)
        xtest_ops(
            disp,
            [("move", 600, 480), ("down", 1), ("sleep", 0.06), ("move", 1500, 1080), ("sleep", 0.08), ("up", 1), ("sleep", 0.25)],
        )
        grab_root(disp, raw_dir / f"{name}_06_postbar.png")

        # Visual Capture 6: Countdown pill
        assert ask_sock(sock, "snip bench -").startswith("ok")
        time.sleep(0.1)
        xtest_ops(disp, [("key", 0x0033), ("sleep", 0.18)])
        grab_root(disp, raw_dir / f"{name}_07_countdown.png")

        # Cancel/let trim settle & read post-capture idle memory
        if name == "rust":
            ask_sock(sock, "cancel")
            ask_sock(sock, "stats trim")
            time.sleep(0.15)
        else:
            xtest_ops(disp, [("key", 0xFF1B), ("sleep", 0.15)])
            ask_sock(sock, "stats trim")
            time.sleep(0.25)
        idle_after = read_mem_mb(proc.pid)

        try:
            ask_sock(sock, "QUIT", timeout=2.0)
        except OSError:
            pass
        proc.wait(timeout=3.0)
        return {
            "cold_start_ms": cold_ms,
            "idle_rss_mb": idle_before[0],
            "idle_pss_mb": idle_before[1],
            "post_snip_rss_mb": idle_after[0],
            "post_snip_pss_mb": idle_after[1],
            "peak_rss_mb": idle_after[2],
            "wake_to_paint_p50_ms": pct(wake_ms, 0.50),
            "wake_to_paint_p95_ms": pct(wake_ms, 0.95),
            "wake_samples_ms": wake_ms,
            "full_4k_p50_ms": pct(full_ms, 0.50),
            "drag_capture_dims": list(cap_dims),
        }
    finally:
        reap(proc)


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_SNIP.exists():
        raise SystemExit(f"Python reference not found: {PY_SNIP}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-snip-"))
    disp, xvfb = start_xvfb()
    bg_proc: subprocess.Popen | None = None
    try:
        bg_env = make_env(disp, tmp / "bg", "dark")
        bg_proc = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", "-c", BG_SCRIPT],
            env=bg_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        time.sleep(0.6)

        py_res = bench_impl(
            "python",
            ["python3", str(PY_SNIP), "--daemon"],
            ["python3", str(PY_SNIP)],
            disp,
            tmp,
            raw_dir,
        )
        rs_res = bench_impl(
            "rust",
            [str(RUST_BIN), "--daemon"],
            [str(RUST_BIN)],
            disp,
            tmp,
            raw_dir,
        )
        rs_res["binary_size_mb"] = round(RUST_BIN.stat().st_size / (1024 * 1024), 2)

        # Compose 200% HiDPI side-by-side proofs
        compose_grid_2x2(
            Image.open(raw_dir / "python_01_idle.png"),
            Image.open(raw_dir / "rust_01_idle.png"),
            Image.open(raw_dir / "python_02_drag.png"),
            Image.open(raw_dir / "rust_02_drag.png"),
            OUT_DIR / "compare_snip_overlay.png",
            f"Python snip.py — Idle Overlay ({py_res['wake_to_paint_p50_ms']} ms)",
            f"Rust nfua-snip-rs — Idle Overlay ({rs_res['wake_to_paint_p50_ms']} ms)",
            "Python snip.py — Region Drag (1041 x 741)",
            "Rust nfua-snip-rs — Region Drag (1041 x 741)",
        )
        compose_pair(
            crop_box(Image.open(raw_dir / "python_03_color.png"), (400, 0, 2600, 1450)),
            crop_box(Image.open(raw_dir / "rust_03_color.png"), (400, 0, 2600, 1450)),
            OUT_DIR / "compare_snip_color_picker.png",
            "Python snip.py — 11x11 Color Picker (200% HiDPI)",
            "Rust nfua-snip-rs — 11x11 Color Picker (200% HiDPI)",
            scale_down=0.6,
        )
        compose_pair(
            crop_box(Image.open(raw_dir / "python_04_editor_dark.png"), (1000, 600, 2900, 1600)),
            crop_box(Image.open(raw_dir / "rust_04_editor_dark.png"), (1000, 600, 2900, 1600)),
            OUT_DIR / "compare_snip_editor_dark.png",
            "Python snip.py — Marker Editor Dark (200% HiDPI)",
            "Rust nfua-snip-rs — Marker Editor Dark (200% HiDPI)",
            scale_down=0.65,
        )
        compose_pair(
            crop_box(Image.open(raw_dir / "python_05_editor_light.png"), (1000, 600, 2900, 1600)),
            crop_box(Image.open(raw_dir / "rust_05_editor_light.png"), (1000, 600, 2900, 1600)),
            OUT_DIR / "compare_snip_editor_light.png",
            "Python snip.py — Marker Editor Light (200% HiDPI)",
            "Rust nfua-snip-rs — Marker Editor Light (200% HiDPI)",
            scale_down=0.65,
        )
        compose_pair(
            crop_box(Image.open(raw_dir / "python_06_postbar.png"), (450, 900, 1800, 1300)),
            crop_box(Image.open(raw_dir / "rust_06_postbar.png"), (450, 900, 1800, 1300)),
            OUT_DIR / "compare_snip_postbar.png",
            "Python snip.py — PostCaptureBar (200% HiDPI)",
            "Rust nfua-snip-rs — PostCaptureBar (200% HiDPI)",
            scale_down=0.9,
        )
        compose_pair(
            crop_box(Image.open(raw_dir / "python_07_countdown.png"), (3400, 0, 3840, 240)),
            crop_box(Image.open(raw_dir / "rust_07_countdown.png"), (3400, 0, 3840, 240)),
            OUT_DIR / "compare_snip_countdown.png",
            "Python — Countdown",
            "Rust — Countdown",
            scale_down=1.0,
        )

        results = {
            "display": disp,
            "resolution": "3840x2160",
            "scale": "200%",
            "python": py_res,
            "rust": rs_res,
            "speedup": {
                "cold_start_x": round(py_res["cold_start_ms"] / max(rs_res["cold_start_ms"], 0.1), 2),
                "wake_to_paint_x": round(
                    py_res["wake_to_paint_p50_ms"] / max(rs_res["wake_to_paint_p50_ms"], 0.1), 2
                ),
                "idle_rss_x": round(py_res["idle_rss_mb"] / max(rs_res["idle_rss_mb"], 0.1), 2),
                "post_snip_rss_x": round(
                    py_res["post_snip_rss_mb"] / max(rs_res["post_snip_rss_mb"], 0.1), 2
                ),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        reap(bg_proc)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
