#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + wake-to-paint latency benchmark:
Python/PyQt6 `nfua-startmenu` (left) vs Rust `nfua-startmenu-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :305..:309 with prlimit --core=1:1.
Never touches :0 or live user configs.
"""

from __future__ import annotations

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
RUST_BIN = ROOT / "target/release/nfua-startmenu-rs"
PY_SRC = Path(os.environ.get("NFUA_STARTMENU_REF", str(ROOT.parent / "nfua-startmenu")))
PY_SM = PY_SRC / "nfua-startmenu.py"
OUT_DIR = ROOT / "bench/out/startmenu_1to1"

SEED_APPS = [
    ("nfua-explorer.desktop", "File Explorer", "system-file-manager", "System;FileManager;"),
    ("nfua-settings.desktop", "Settings", "preferences-system", "Settings;"),
    ("nfua-games.desktop", "Game Library", "applications-games", "Game;"),
    ("nfua-calc.desktop", "Calculator", "accessories-calculator", "Utility;"),
    ("nfua-notepad.desktop", "Notepad", "accessories-text-editor", "Utility;"),
    ("nfua-paint.desktop", "Paint", "applications-graphics", "Graphics;"),
    ("nfua-terminal.desktop", "Terminal", "utilities-terminal", "System;TerminalEmulator;"),
    ("nfua-clock.desktop", "Clock", "preferences-system-time", "Utility;"),
    ("nfua-photoviewer.desktop", "Photo Viewer", "image-x-generic", "Graphics;Viewer;"),
]

CLASSIC_PINNED = [
    "nfua-explorer.desktop",
    "nfua-settings.desktop",
    "nfua-games.desktop",
    "nfua-calc.desktop",
    "nfua-notepad.desktop",
]

MODERN_PINNED = [
    "nfua-explorer.desktop",
    "nfua-settings.desktop",
    "nfua-games.desktop",
    "nfua-calc.desktop",
    "nfua-notepad.desktop",
    "nfua-paint.desktop",
    "nfua-terminal.desktop",
    "nfua-clock.desktop",
    "nfua-photoviewer.desktop",
]

MODERN_FOLDERS = [
    {
        "id": "folder-1",
        "name": "Utilities",
        "apps": ["nfua-calc.desktop", "nfua-notepad.desktop", "nfua-clock.desktop"],
    }
]


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    rss_kb = 0.0
    hwm_kb = 0.0
    pss_kb = 0.0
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
    return (
        round(rss_kb / 1024.0, 2),
        round(pss_kb / 1024.0, 2),
        round(hwm_kb / 1024.0, 2),
    )


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(305, 310):
        if Path(f"/tmp/.X{d}-lock").exists() or Path(f"/tmp/.X11-unix/X{d}").exists():
            continue
        p = subprocess.Popen(
            ["Xvfb", f":{d}", "-screen", "0", "3840x2160x24", "-dpi", "96", "-noreset"],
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
    raise RuntimeError("No free Xvfb display in :305..:309")


def make_env(
    display: str,
    tmp: Path,
    theme: str,
    sm_cfg: dict,
    sock_path: Path,
    corner_radius: int = 8,
) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    data = home / ".local/share"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/startmenu").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/frames").mkdir(parents=True, exist_ok=True)
    (data / "applications").mkdir(parents=True, exist_ok=True)
    (home / "Documents").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)

    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/frames/settings.json").write_text(json.dumps({"corner_radius": corner_radius}))
    (cfg / "nfua/startmenu/config.json").write_text(json.dumps(sm_cfg))

    for fname, name, icon, cats in SEED_APPS:
        (data / "applications" / fname).write_text(
            f"[Desktop Entry]\nType=Application\nName={name}\nExec=true\nIcon={icon}\nCategories={cats}\n"
        )

    doc_p = home / "Documents/Quarterly_Notes.txt"
    doc_p.write_text("NFUA OS local document fixture\n")
    xbel = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<xbel version="1.0">\n'
        f'  <bookmark href="file://{doc_p}" added="2026-12-01T10:00:00Z" '
        'modified="2026-12-01T10:00:00Z" visited="2026-12-01T10:00:00Z"/>\n'
        "</xbel>\n"
    )
    (data / "recently-used.xbel").write_text(xbel)

    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "USER": "nfua",
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(data),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_STARTMENU_DRYRUN": "1",
        "NFUA_STARTMENU_SERVER": str(sock_path),
        "NFUA_STARTMENU_ICONS_DIR": str(PY_SRC / "icons/category"),
    }


def ask_sock(sock_path: Path, cmd: str) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(3.0)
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


def wait_sock(sock_path: Path, timeout: float = 8.0) -> None:
    dl = time.monotonic() + timeout
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING") == "PONG":
                    return
            except OSError:
                pass
        time.sleep(0.02)
    raise TimeoutError(f"Socket never became ready: {sock_path}")


def grab_root_crop(display: str, out_png: Path) -> tuple[int, int]:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); pm = app.primaryScreen().grabWindow(0); pm.save(sys.argv[1])",
            str(out_png),
        ],
        env={
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": display,
            "QT_QPA_PLATFORM": "xcb",
        },
        check=True,
    )
    im = Image.open(out_png).convert("RGB")
    bbox = im.getbbox()
    if bbox:
        im = im.crop(bbox)
    im.save(out_png)
    return im.size


def compose_side_by_side(
    left_path: Path, right_path: Path, out_path: Path, left_lbl: str, right_lbl: str
) -> None:
    l_im = Image.open(left_path).convert("RGB")
    r_im = Image.open(right_path).convert("RGB")
    target_h = max(l_im.height, r_im.height)
    pad = 24
    hdr = 52
    total_w = l_im.width + r_im.width + pad * 3
    total_h = target_h + hdr + pad * 2
    canvas = Image.new("RGB", (total_w, total_h), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 22)
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 14), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + l_im.width, 14), right_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(l_im, (pad, hdr))
    canvas.paste(r_im, (pad * 2 + l_im.width, hdr))
    canvas.save(out_path)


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


def capture_pair(
    disp: str,
    tmp: Path,
    tag: str,
    theme: str,
    sm_cfg: dict,
    out_raw: Path,
    measure_perf: bool = False,
) -> dict:
    # 1. Python capture (+ optional perf)
    py_dir = tmp / f"py_{tag}"
    py_sock = py_dir / "rt/py.sock"
    py_env = make_env(disp, py_dir, theme, sm_cfg, py_sock)
    t_py0 = time.perf_counter()
    py_proc = subprocess.Popen(
        ["prlimit", "--core=1:1", "python3", str(PY_SM), "--daemon"],
        env=py_env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    py_metrics: dict = {}
    try:
        wait_sock(py_sock)
        py_cold_ms = round((time.perf_counter() - t_py0) * 1000.0, 2)
        time.sleep(0.3)
        py_idle = read_mem_mb(py_proc.pid)
        py_wakes: list[float] = []
        if measure_perf:
            for _ in range(10):
                t0 = time.perf_counter()
                ask_sock(py_sock, "t")
                py_wakes.append(round((time.perf_counter() - t0) * 1000.0, 2))
                time.sleep(0.06)
                ask_sock(py_sock, "t")
                time.sleep(0.28)
        ask_sock(py_sock, "t")
        time.sleep(0.40)
        py_open_mem = read_mem_mb(py_proc.pid)
        py_png = out_raw / f"py_{tag}.png"
        py_sz = grab_root_crop(disp, py_png)
        ask_sock(py_sock, "t")
        time.sleep(0.20)
        py_after_hide = read_mem_mb(py_proc.pid)
        ask_sock(py_sock, "q")
        py_proc.wait(timeout=3.0)
        py_metrics = {
            "cold_start_ms": py_cold_ms,
            "idle_rss_mb": py_idle[0],
            "idle_pss_mb": py_idle[1],
            "open_rss_mb": py_open_mem[0],
            "after_hide_rss_mb": py_after_hide[0],
            "peak_rss_mb": py_after_hide[2],
            "wake_p50_ms": pct(py_wakes, 0.50),
            "wake_p95_ms": pct(py_wakes, 0.95),
            "shot_size": list(py_sz),
        }
    finally:
        reap(py_proc)

    # 2. Rust capture (+ optional perf)
    rs_dir = tmp / f"rs_{tag}"
    rs_sock = rs_dir / "rt/rs.sock"
    rs_env = make_env(disp, rs_dir, theme, sm_cfg, rs_sock)
    t_rs0 = time.perf_counter()
    rs_proc = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"],
        env=rs_env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    rs_metrics: dict = {}
    try:
        wait_sock(rs_sock)
        rs_cold_ms = round((time.perf_counter() - t_rs0) * 1000.0, 2)
        time.sleep(0.15)
        rs_idle = read_mem_mb(rs_proc.pid)
        rs_wakes: list[float] = []
        if measure_perf:
            for _ in range(15):
                t0 = time.perf_counter()
                ask_sock(rs_sock, "SHOW")
                rs_wakes.append(round((time.perf_counter() - t0) * 1000.0, 2))
                time.sleep(0.03)
                ask_sock(rs_sock, "HIDE")
                time.sleep(0.03)
        ask_sock(rs_sock, "SHOW")
        time.sleep(0.15)
        rs_open_mem = read_mem_mb(rs_proc.pid)
        rs_png = out_raw / f"rs_{tag}.png"
        rs_sz = grab_root_crop(disp, rs_png)
        ask_sock(rs_sock, "HIDE")
        time.sleep(0.15)
        rs_after_hide = read_mem_mb(rs_proc.pid)
        ask_sock(rs_sock, "q")
        rs_proc.wait(timeout=3.0)
        rs_metrics = {
            "cold_start_ms": rs_cold_ms,
            "idle_rss_mb": rs_idle[0],
            "idle_pss_mb": rs_idle[1],
            "open_rss_mb": rs_open_mem[0],
            "after_hide_rss_mb": rs_after_hide[0],
            "peak_rss_mb": rs_after_hide[2],
            "wake_p50_ms": pct(rs_wakes, 0.50),
            "wake_p95_ms": pct(rs_wakes, 0.95),
            "shot_size": list(rs_sz),
        }
    finally:
        reap(rs_proc)

    return {"python": py_metrics, "rust": rs_metrics}


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_SM.exists():
        raise SystemExit(f"Python reference not found: {PY_SM}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-startmenu-"))
    disp, xvfb = start_xvfb()
    try:
        classic_cfg = {
            "layout": "classic",
            "size_preset": "normal",
            "pinned": CLASSIC_PINNED,
        }
        modern_cfg = {
            "layout": "modern",
            "size_preset": "normal",
            "modern_show_recent": True,
            "pinned": MODERN_PINNED,
            "pinned_folders": MODERN_FOLDERS,
        }

        classic_dark = capture_pair(disp, tmp, "classic_dark", "dark", classic_cfg, raw_dir, measure_perf=True)
        modern_dark = capture_pair(disp, tmp, "modern_dark", "dark", modern_cfg, raw_dir, measure_perf=True)
        classic_light = capture_pair(disp, tmp, "classic_light", "light", classic_cfg, raw_dir, measure_perf=False)
        modern_light = capture_pair(disp, tmp, "modern_light", "light", modern_cfg, raw_dir, measure_perf=False)

        compose_side_by_side(
            raw_dir / "py_classic_dark.png",
            raw_dir / "rs_classic_dark.png",
            OUT_DIR / "compare_startmenu_classic.png",
            f"Python Classic Dark ({classic_dark['python']['after_hide_rss_mb']} MB RSS)",
            f"Rust Classic Dark ({classic_dark['rust']['after_hide_rss_mb']} MB RSS · {classic_dark['rust']['wake_p50_ms']} ms)",
        )
        compose_side_by_side(
            raw_dir / "py_modern_dark.png",
            raw_dir / "rs_modern_dark.png",
            OUT_DIR / "compare_startmenu_modern.png",
            f"Python Modern R36 ({modern_dark['python']['after_hide_rss_mb']} MB RSS)",
            f"Rust Modern R36 ({modern_dark['rust']['after_hide_rss_mb']} MB RSS · {modern_dark['rust']['wake_p50_ms']} ms)",
        )
        compose_side_by_side(
            raw_dir / "py_classic_light.png",
            raw_dir / "rs_classic_light.png",
            OUT_DIR / "compare_startmenu_light.png",
            "Python Classic Light (200% HiDPI)",
            "Rust Classic Light (200% HiDPI)",
        )
        compose_side_by_side(
            raw_dir / "py_modern_light.png",
            raw_dir / "rs_modern_light.png",
            OUT_DIR / "compare_startmenu_modern_light.png",
            "Python Modern Light (200% HiDPI)",
            "Rust Modern Light (200% HiDPI)",
        )

        results = {
            "display": disp,
            "scale": "200% (3840x2160)",
            "classic_dark": classic_dark,
            "modern_dark": modern_dark,
            "classic_light": classic_light,
            "modern_light": modern_light,
            "proofs": {
                "classic": str(OUT_DIR / "compare_startmenu_classic.png"),
                "modern": str(OUT_DIR / "compare_startmenu_modern.png"),
                "light": str(OUT_DIR / "compare_startmenu_light.png"),
                "modern_light": str(OUT_DIR / "compare_startmenu_modern_light.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
