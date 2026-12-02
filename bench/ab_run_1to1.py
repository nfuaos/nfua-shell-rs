#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + IPC latency benchmark:
Python/PyQt6 `nfua-run` (left) vs Rust `nfua-run-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :230..:234 with prlimit --core=1:1.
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
RUST_BIN = ROOT / "target/release/nfua-run-rs"
PY_SRC = ROOT.parent / "nfua-run"
PY_RUN = PY_SRC / "run.py"
OUT_DIR = ROOT / "bench/out/run_1to1"

HISTORY = ["notepad", "calc", "taskmgr", "cmd", "https://example.com"]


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
    for d in range(230, 235):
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
    raise RuntimeError("No free Xvfb display in :230..:234")


def make_env(display: str, tmp: Path, theme: str) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/run").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/run/history.json").write_text(json.dumps({"items": HISTORY}))
    return {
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
        "NFUA_RUN_DRYRUN": "1",
        "NFUA_RUN_NO_PORTAL": "1",
    }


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


def wait_sock(sock_path: Path, expect: tuple[str, ...] = ("PONG", "OK")) -> None:
    dl = time.monotonic() + 5.0
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING") in expect:
                    return
            except OSError:
                pass
        time.sleep(0.015)
    raise TimeoutError(f"Socket never became ready: {sock_path}")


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


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_RUN.exists():
        raise SystemExit(f"Python reference not found: {PY_RUN}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-run-"))
    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        # ------------------------------------------------------------------
        # 1. Cold-start latency (5 runs Rust, 3 runs Python)
        # ------------------------------------------------------------------
        rs_cold_runs: list[float] = []
        for idx in range(5):
            env_c = make_env(disp, tmp / f"rs_cold_{idx}", "dark")
            shot_p = tmp / f"rs_cold_{idx}.png"
            t0 = time.perf_counter()
            r = subprocess.run(
                [
                    "prlimit",
                    "--core=1:1",
                    str(RUST_BIN),
                    "--standalone",
                    "--dry-run",
                    "--shot",
                    str(shot_p),
                ],
                env=env_c,
                capture_output=True,
                text=True,
                check=True,
            )
            wall_ms = (time.perf_counter() - t0) * 1000.0
            info = json.loads(r.stdout.strip())
            rs_cold_runs.append(round(float(info.get("open_ms", wall_ms)), 2))

        py_cold_runs: list[float] = []
        for idx in range(3):
            env_c = make_env(disp, tmp / f"py_cold_{idx}", "dark")
            sock_py = Path(env_c["XDG_RUNTIME_DIR"]) / f"py-cold-{idx}.sock"
            env_c["NFUA_RUN_SERVER"] = str(sock_py)
            env_c["NFUA_RUN_T0"] = f"{time.time():.6f}"
            p = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_RUN)],
                env=env_c,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                text=True,
            )
            procs.append(p)
            wait_sock(sock_py)
            time.sleep(0.15)
            ask_sock(sock_py, "QUIT")
            _, err_txt = p.communicate(timeout=4.0)
            for ln in err_txt.splitlines():
                if "visible after" in ln:
                    ms = float(ln.split("visible after")[1].strip().split()[0])
                    py_cold_runs.append(round(ms, 2))
                    break

        # ------------------------------------------------------------------
        # 2. Active RSS/PSS/Peak + Wake/IPC latency + Dark, Light, Dropdown (Rust)
        # ------------------------------------------------------------------
        env_rs = make_env(disp, tmp / "rs_live", "dark")
        sock_rs = Path(env_rs["XDG_RUNTIME_DIR"]) / "rs-bench.sock"
        rs = subprocess.Popen(
            [
                "prlimit",
                "--core=1:1",
                str(RUST_BIN),
                "--standalone",
                "--dry-run",
                "--test-sock",
                str(sock_rs),
            ],
            env=env_rs,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(rs)
        wait_sock(sock_rs)
        time.sleep(0.25)
        rs_rss, rs_pss, rs_peak = read_mem_mb(rs.pid)

        rs_wake_ms: list[float] = []
        for _ in range(15):
            t0 = time.perf_counter()
            ask_sock(sock_rs, "SHOW\t=notepad")
            rs_wake_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))

        ask_sock(sock_rs, f"SHOT {raw_dir / 'rs_dark.png'}")
        ask_sock(sock_rs, "THEME light")
        time.sleep(0.08)
        ask_sock(sock_rs, f"SHOT {raw_dir / 'rs_light.png'}")
        ask_sock(sock_rs, "THEME dark")
        ask_sock(sock_rs, "OPEN_DROPDOWN")
        time.sleep(0.08)
        ask_sock(sock_rs, f"SHOT {raw_dir / 'rs_dropdown.png'}")
        ask_sock(sock_rs, "QUIT")
        reap(rs)

        # ------------------------------------------------------------------
        # 3. Active RSS/PSS/Peak + Wake/IPC latency + Dark, Light, Dropdown (Python)
        # ------------------------------------------------------------------
        py_rss = py_pss = py_peak = 0.0
        py_wake_ms: list[float] = []
        for mode in ("dark", "light"):
            env_py = make_env(disp, tmp / f"py_{mode}", mode)
            sock_py = Path(env_py["XDG_RUNTIME_DIR"]) / f"py-{mode}.sock"
            env_py["NFUA_RUN_SERVER"] = str(sock_py)
            py = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_RUN)],
                env=env_py,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(py)
            wait_sock(sock_py)
            time.sleep(0.4)
            if mode == "dark":
                py_rss, py_pss, py_peak = read_mem_mb(py.pid)
                for _ in range(15):
                    t0 = time.perf_counter()
                    ask_sock(sock_py, "SHOW\t=notepad")
                    py_wake_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))
            grab_root_crop(disp, raw_dir / f"py_{mode}.png")
            ask_sock(sock_py, "QUIT")
            reap(py)

        # Python Dropdown open capture
        env_dd = make_env(disp, tmp / "py_dd", "dark")
        dd_script = tmp / "py_dd.py"
        dd_script.write_text(
            "import sys\n"
            f"sys.path.insert(0, {str(PY_SRC)!r})\n"
            "import wire\n"
            "from nfua_common import scale\n"
            "scale.qt_scaling_off(wire.APP)\n"
            "import app as runapp\n"
            "from PyQt6.QtCore import QTimer\n"
            "qapp, dlg = runapp.build(None)\n"
            "dlg.show()\n"
            "QTimer.singleShot(250, lambda: dlg.combo.showPopup())\n"
            "QTimer.singleShot(2200, qapp.quit)\n"
            "qapp.exec()\n",
            encoding="utf-8",
        )
        py_dd = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(dd_script)],
            env=env_dd,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(py_dd)
        time.sleep(1.0)
        grab_root_crop(disp, raw_dir / "py_dropdown.png")
        reap(py_dd)

        # ------------------------------------------------------------------
        # 4. Compose Side-by-Side 200% HiDPI Proof PNGs
        # ------------------------------------------------------------------
        rs_cold_p50 = pct(rs_cold_runs, 0.50)
        rs_cold_p95 = pct(rs_cold_runs, 0.95)
        py_cold_p50 = pct(py_cold_runs, 0.50)
        py_cold_p95 = pct(py_cold_runs, 0.95)

        compose_side_by_side(
            raw_dir / "py_dark.png",
            raw_dir / "rs_dark.png",
            OUT_DIR / "compare_run_dark.png",
            f"Python/PyQt6 nfua-run (Dark — {py_rss:.1f} MB RSS, {py_cold_p50:.0f} ms)",
            f"Rust nfua-run-rs 1:1 (Dark — {rs_rss:.1f} MB RSS, {rs_cold_p50:.1f} ms)",
        )
        compose_side_by_side(
            raw_dir / "py_light.png",
            raw_dir / "rs_light.png",
            OUT_DIR / "compare_run_light.png",
            f"Python/PyQt6 nfua-run (Light — {py_rss:.1f} MB RSS)",
            f"Rust nfua-run-rs 1:1 (Light — {rs_rss:.1f} MB RSS)",
        )
        compose_side_by_side(
            raw_dir / "py_dropdown.png",
            raw_dir / "rs_dropdown.png",
            OUT_DIR / "compare_run_dropdown.png",
            "Python/PyQt6 nfua-run (MRU Dropdown, 200% HiDPI)",
            "Rust nfua-run-rs 1:1 (MRU Dropdown, 200% HiDPI)",
        )

        results = {
            "display": disp,
            "scale": "200% (3840x2160, QT_SCREEN_SCALE_FACTORS=2)",
            "python_reference": {
                "active_rss_mb": py_rss,
                "active_pss_mb": py_pss,
                "peak_rss_mb": py_peak,
                "cold_start_ms_runs": py_cold_runs,
                "cold_start_p50_ms": py_cold_p50,
                "cold_start_p95_ms": py_cold_p95,
                "wake_ipc_p50_ms": pct(py_wake_ms, 0.50),
                "wake_ipc_p95_ms": pct(py_wake_ms, 0.95),
            },
            "rust_1to1": {
                "active_rss_mb": rs_rss,
                "active_pss_mb": rs_pss,
                "peak_rss_mb": rs_peak,
                "cold_start_ms_runs": rs_cold_runs,
                "cold_start_p50_ms": rs_cold_p50,
                "cold_start_p95_ms": rs_cold_p95,
                "wake_ipc_p50_ms": pct(rs_wake_ms, 0.50),
                "wake_ipc_p95_ms": pct(rs_wake_ms, 0.95),
                "binary_size_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
            },
            "speedup": {
                "rss_reduction_x": round(py_rss / max(rs_rss, 0.1), 2),
                "pss_reduction_x": round(py_pss / max(rs_pss, 0.1), 2),
                "cold_start_speedup_x": round(py_cold_p50 / max(rs_cold_p50, 0.1), 2)
                if py_cold_p50 > 0
                else 0.0,
            },
            "screenshots": [
                str(OUT_DIR / "compare_run_dark.png"),
                str(OUT_DIR / "compare_run_light.png"),
                str(OUT_DIR / "compare_run_dropdown.png"),
            ],
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        for p in reversed(procs):
            reap(p)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
