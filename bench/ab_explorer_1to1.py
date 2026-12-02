#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency benchmark:
Python/PyQt6 `nfua-explorer` (left) vs Rust `nfua-explorer-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb displays :320..:324 with prlimit --core=1:1,
isolated HOME / XDG_CONFIG_HOME / XDG_RUNTIME_DIR, and NFUA_EXPLORER_FENCE.
Never touches :0 or live user configs.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-explorer-rs"
OUT_DIR = ROOT / "bench/out/explorer_1to1"


def find_py_explorer() -> Path:
    env_p = os.environ.get("NFUA_PY_EXPLORER")
    if env_p and Path(env_p).is_file():
        return Path(env_p)
    for anc in [ROOT.parent, ROOT.parent.parent]:
        cand = anc / "nfua-explorer/run.py"
        if cand.is_file():
            return cand
    pkg = Path("/usr/lib/nfua/nfua-explorer/run.py")
    if pkg.is_file():
        return pkg
    raise SystemExit("Python reference nfua-explorer/run.py not found")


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
    return (round(rss_kb / 1024.0, 2), round(pss_kb / 1024.0, 2), round(hwm_kb / 1024.0, 2))


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(320, 325):
        if Path(f"/tmp/.X{d}-lock").exists() or Path(f"/tmp/.X11-unix/X{d}").exists():
            continue
        p = subprocess.Popen(
            ["Xvfb", f":{d}", "-screen", "0", "3840x2160x24", "-dpi", "96", "-noreset", "-nolisten", "tcp"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 4.0
        while time.monotonic() < dl:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        reap(p)
    raise RuntimeError("No free Xvfb display in :320..:324")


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


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str | None:
    try:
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
    except OSError:
        return None


def wait_sock_ready(sock_path: Path, timeout: float = 6.0) -> float:
    t0 = time.monotonic()
    dl = t0 + timeout
    while time.monotonic() < dl:
        r = ask_sock(sock_path, "PING", timeout=0.25)
        if r == "PONG":
            return (time.monotonic() - t0) * 1000.0
        time.sleep(0.01)
    raise TimeoutError(f"Socket did not answer PING: {sock_path}")


def make_fixture(display: str, tmp: Path, theme: str, py_icons_dir: Path) -> tuple[dict[str, str], Path, Path]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    sample = home / "DemoFolder"
    (sample / "Documents").mkdir(parents=True)
    (sample / "Projects").mkdir(parents=True)
    (sample / "Screenshots").mkdir(parents=True)
    (sample / "notes.txt").write_text("Hello NFUA Explorer\n")
    (sample / "report.pdf").write_bytes(b"%PDF-1.4\n")
    (sample / "clip.mp4").write_bytes(b"\x00" * 4096)
    (sample / "archive.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)
    (sample / "StudioApp.AppImage").write_text("#!/bin/sh\necho hi\n")
    for sub in ("Desktop", "Downloads", "Documents", "Pictures"):
        (home / sub).mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/explorer").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/explorer/config.json").write_text(json.dumps({"nav_width": 200}))
    sock = rt / "explorer.sock"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_EXPLORER_SERVER": str(sock),
        "NFUA_EXPLORER_FENCE": str(tmp),
        "NFUA_EXPLORER_ICONS": str(py_icons_dir),
    }
    return env, sample, sock


def grab_root_crop(display: str, out_png: Path) -> None:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); scr = app.primaryScreen(); "
            "pm = scr.grabWindow(0); pm.save(sys.argv[1])",
            str(out_png),
        ],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display, "QT_QPA_PLATFORM": "xcb"},
        check=True,
    )
    im = Image.open(out_png).convert("RGB")
    bbox = im.getbbox()
    if bbox:
        im = im.crop(bbox)
    im.save(out_png)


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
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 24)
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 14), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + l_im.width, 14), right_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(l_im, (pad, hdr))
    canvas.paste(r_im, (pad * 2 + l_im.width, hdr))
    canvas.save(out_path)


def capture_case(
    display: str,
    py_run: Path,
    py_icons: Path,
    case_name: str,
    theme: str,
    target_kind: str,
) -> dict:
    tmp_py = Path(tempfile.mkdtemp(prefix=f"nfua-explorer-test-py-{case_name}-"))
    tmp_rs = Path(tempfile.mkdtemp(prefix=f"nfua-explorer-test-rs-{case_name}-"))
    py_png = OUT_DIR / f"py_{case_name}.png"
    rs_png = OUT_DIR / f"rs_{case_name}.png"
    cmp_png = OUT_DIR / f"compare_explorer_{case_name}.png"

    try:
        # --- Python reference ---
        env_py, sample_py, sock_py = make_fixture(display, tmp_py, theme, py_icons)
        arg_py = str(sample_py) if target_kind == "folder" else "This PC"
        t0 = time.monotonic()
        p_py = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(py_run), arg_py],
            env=env_py,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            py_cold_ms = wait_sock_ready(sock_py, timeout=8.0)
            time.sleep(0.8)
            py_rss, py_pss, py_hwm = read_mem_mb(p_py.pid)
            grab_root_crop(display, py_png)
        finally:
            ask_sock(sock_py, "QUIT", timeout=1.0)
            reap(p_py)

        # --- Rust native release ---
        env_rs, sample_rs, sock_rs = make_fixture(display, tmp_rs, theme, py_icons)
        arg_rs = str(sample_rs) if target_kind == "folder" else "This PC"
        p_rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), arg_rs],
            env=env_rs,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            rs_cold_ms = wait_sock_ready(sock_rs, timeout=5.0)
            time.sleep(0.25)
            rs_rss, rs_pss, rs_hwm = read_mem_mb(p_rs.pid)
            grab_root_crop(display, rs_png)
            # Measure wake-to-paint latency over 7 OPEN commands
            wake_samples = []
            for _ in range(7):
                t_w = time.monotonic()
                ask_sock(sock_rs, f"OPEN\t{arg_rs}", timeout=2.0)
                wake_samples.append((time.monotonic() - t_w) * 1000.0)
            wake_samples.sort()
            wake_p50 = round(statistics.median(wake_samples), 2)
            wake_p95 = round(wake_samples[min(len(wake_samples) - 1, int(len(wake_samples) * 0.95))], 2)
        finally:
            ask_sock(sock_rs, "QUIT", timeout=1.0)
            reap(p_rs)

        compose_side_by_side(
            py_png,
            rs_png,
            cmp_png,
            f"Python nfua-explorer ({case_name}) — {py_rss} MB RSS / {py_cold_ms:.0f} ms",
            f"Rust nfua-explorer-rs ({case_name}) — {rs_rss} MB RSS / {rs_cold_ms:.0f} ms",
        )

        return {
            "python": {
                "cold_start_ms": round(py_cold_ms, 2),
                "rss_mb": py_rss,
                "pss_mb": py_pss,
                "peak_rss_mb": py_hwm,
            },
            "rust": {
                "cold_start_ms": round(rs_cold_ms, 2),
                "rss_mb": rs_rss,
                "pss_mb": rs_pss,
                "peak_rss_mb": rs_hwm,
                "wake_paint_p50_ms": wake_p50,
                "wake_paint_p95_ms": wake_p95,
            },
            "compare_png": str(cmp_png),
        }
    finally:
        shutil.rmtree(tmp_py, ignore_errors=True)
        shutil.rmtree(tmp_rs, ignore_errors=True)


def main() -> None:
    if not RUST_BIN.is_file():
        raise SystemExit(f"Release binary missing: {RUST_BIN}")
    py_run = find_py_explorer()
    py_icons = py_run.parent / "icons"
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    disp, xvfb = start_xvfb()
    try:
        results = {
            "display": disp,
            "scale": "200% (3840x2160)",
            "rust_bin_bytes": RUST_BIN.stat().st_size,
            "cases": {},
        }
        results["cases"]["dark"] = capture_case(disp, py_run, py_icons, "dark", "dark", "folder")
        results["cases"]["light"] = capture_case(disp, py_run, py_icons, "light", "light", "folder")
        results["cases"]["thispc"] = capture_case(disp, py_run, py_icons, "thispc", "dark", "thispc")

        out_json = OUT_DIR / "results.json"
        out_json.write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        reap(xvfb)


if __name__ == "__main__":
    main()
