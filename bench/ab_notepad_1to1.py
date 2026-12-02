#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start benchmark:
Python/PyQt6 `nfua-notepad` (left) vs Rust `nfua-notepad-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :140..:149 with prlimit --core=1:1.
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
RUST_BIN = ROOT / "target/release/nfua-notepad-rs"
PY_BIN = Path.home() / ".local/bin/nfua-notepad"
OUT_DIR = ROOT / "bench/out/notepad_1to1"

SAMPLE_TEXT = (
    "# NFUA OS Native Notepad\n"
    "\n"
    "The quick brown fox jumps over the lazy dog 0123456789.\n"
    "Ukrainian Cyrillic UTF-8: Привіт Київ — є і ї ґ!\n"
    "\n"
    "Shortcuts:\n"
    "  Ctrl+F / Ctrl+H  Find & Replace\n"
    "  Ctrl+Z / Ctrl+Y  Undo / Redo\n"
    "  Ctrl+S           Save file\n"
    "  Ctrl+G           Go To line\n"
)


def read_mem_mb(pid: int) -> tuple[float, float]:
    rss_kb = 0.0
    pss_kb = 0.0
    try:
        for ln in Path(f"/proc/{pid}/status").read_text().splitlines():
            if ln.startswith("VmRSS:"):
                rss_kb = float(ln.split()[1])
                break
    except OSError:
        pass
    try:
        for ln in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if ln.startswith("Pss:"):
                pss_kb = float(ln.split()[1])
                break
    except OSError:
        pass
    return (round(rss_kb / 1024.0, 2), round(pss_kb / 1024.0, 2))


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(140, 150):
        if Path(f"/tmp/.X{d}-lock").exists():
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
    raise RuntimeError("No free Xvfb display in :140..:149")


def make_env(display: str, tmp: Path, theme: str) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/notepad").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/notepad/settings.json").write_text(
        json.dumps(
            {
                "width": 1000,
                "height": 640,
                "x": 100,
                "y": 100,
                "theme": theme,
                "statusbar": True,
                "wrap": False,
                "zoom": 100,
                "font_pt": 11.0,
            }
        )
    )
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
        "NFUA_NOTEPAD_NO_RESTORE": "1",
        "NFUA_NOTEPAD_NO_PORTAL": "1",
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
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display, "QT_QPA_PLATFORM": "xcb"},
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


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_BIN.exists():
        raise SystemExit(f"Python reference not found: {PY_BIN}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-np-"))
    sample = tmp / "sample.txt"
    sample.write_text(SAMPLE_TEXT, encoding="utf-8")

    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        # ------------------------------------------------------------------
        # 1. Cold-start latency (5 runs each)
        # ------------------------------------------------------------------
        rs_cold_runs: list[float] = []
        for idx in range(5):
            env_c = make_env(disp, tmp / f"rs_cold_{idx}", "light")
            shot_p = tmp / f"cold_{idx}.png"
            t0 = time.perf_counter()
            r = subprocess.run(
                ["prlimit", "--core=1:1", str(RUST_BIN), str(sample), "--standalone", "--shot", str(shot_p)],
                env=env_c,
                capture_output=True,
                text=True,
                check=True,
            )
            wall_ms = round((time.perf_counter() - t0) * 1000.0, 2)
            info = json.loads(r.stdout.strip())
            rs_cold_runs.append(round(float(info.get("open_ms", wall_ms)), 2))

        py_cold_runs: list[float] = []
        for idx in range(3):
            env_c = make_env(disp, tmp / f"py_cold_{idx}", "light")
            env_c["NFUA_NOTEPAD_T0"] = f"{time.time():.6f}"
            r = subprocess.run(
                ["prlimit", "--core=1:1", str(PY_BIN), str(sample)],
                env=env_c,
                capture_output=True,
                text=True,
                timeout=10.0,
            )
            for ln in r.stdout.splitlines():
                if "first paint after" in ln:
                    ms = float(ln.split("first paint after")[1].strip().split()[0])
                    py_cold_runs.append(round(ms, 2))
                    break

        # ------------------------------------------------------------------
        # 2. Active RSS/PSS + Light, Dark, and Find+Select captures — Rust
        # ------------------------------------------------------------------
        env_rs = make_env(disp, tmp / "rs_live", "light")
        sock = Path(env_rs["XDG_RUNTIME_DIR"]) / "np-bench.sock"
        rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), str(sample), "--standalone", "--test-sock", str(sock)],
            env=env_rs,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(rs)
        dl = time.monotonic() + 5.0
        while time.monotonic() < dl:
            if sock.exists():
                try:
                    if ask_sock(sock, "PING") == "PONG":
                        break
                except OSError:
                    pass
            time.sleep(0.02)
        time.sleep(0.3)
        rs_rss, rs_pss = read_mem_mb(rs.pid)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_light.png'}")
        ask_sock(sock, "THEME dark")
        time.sleep(0.1)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_dark.png'}")
        ask_sock(sock, "THEME light")
        ask_sock(sock, "FIND Київ")
        time.sleep(0.1)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_find_select.png'}")
        ask_sock(sock, "QUIT")
        reap(rs)

        # ------------------------------------------------------------------
        # 3. Active RSS/PSS + Light, Dark, and Find+Select captures — Python
        # ------------------------------------------------------------------
        py_rss = 0.0
        py_pss = 0.0
        for mode in ("light", "dark"):
            env_py = make_env(disp, tmp / f"py_{mode}", mode)
            py = subprocess.Popen(
                ["prlimit", "--core=1:1", str(PY_BIN), str(sample)],
                env=env_py,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(py)
            time.sleep(1.4)
            if mode == "light":
                py_rss, py_pss = read_mem_mb(py.pid)
            grab_root_crop(disp, raw_dir / f"py_{mode}.png")
            reap(py)

        # Python Find + Selection capture (light mode, Find 'Київ' + selection highlight)
        env_py_f2 = make_env(disp, tmp / "py_find2", "light")
        py_src_dir = str(ROOT.parent / "nfua-notepad")
        hook_script = tmp / "py_find_shot.py"
        hook_script.write_text(
            "import sys\n"
            f"sys.path.insert(0, {py_src_dir!r})\n"
            "import notepad\n"
            "from PyQt6.QtCore import QTimer\n"
            "def hook(app, w):\n"
            "    def go():\n"
            "        w.settings['find']['what'] = 'Київ'\n"
            "        w.find_open()\n"
            "        w.find_next(True, dialog=w.find_dlg)\n"
            "        if w.find_dlg is not None:\n"
            "            w.find_dlg.move(w.x() + 540, w.y() + 80)\n"
            "    QTimer.singleShot(450, go)\n"
            "notepad._MAIN_HOOK = hook\n"
            f"sys.exit(notepad.main(['notepad.py', {str(sample)!r}]))\n",
            encoding="utf-8",
        )
        py_f2 = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(hook_script)],
            env=env_py_f2,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(py_f2)
        time.sleep(1.6)
        grab_root_crop(disp, raw_dir / "py_find_select.png")
        reap(py_f2)

        # ------------------------------------------------------------------
        # 4. Compose 200% HiDPI Side-by-Side Comparison PNGs
        # ------------------------------------------------------------------
        rs_cold_p50 = sorted(rs_cold_runs)[len(rs_cold_runs) // 2]
        py_cold_p50 = sorted(py_cold_runs)[len(py_cold_runs) // 2] if py_cold_runs else 0.0

        compose_side_by_side(
            raw_dir / "py_light.png",
            raw_dir / "rs_light.png",
            OUT_DIR / "compare_notepad_light.png",
            f"Python/PyQt6 nfua-notepad (Light — {py_rss:.1f} MB RSS, {py_cold_p50:.0f} ms)",
            f"Rust nfua-notepad-rs 1:1 (Light — {rs_rss:.1f} MB RSS, {rs_cold_p50:.1f} ms)",
        )
        compose_side_by_side(
            raw_dir / "py_dark.png",
            raw_dir / "rs_dark.png",
            OUT_DIR / "compare_notepad_dark.png",
            f"Python/PyQt6 nfua-notepad (Dark — {py_rss:.1f} MB RSS)",
            f"Rust nfua-notepad-rs 1:1 (Dark — {rs_rss:.1f} MB RSS)",
        )
        compose_side_by_side(
            raw_dir / "py_find_select.png",
            raw_dir / "rs_find_select.png",
            OUT_DIR / "compare_notepad_find_select.png",
            "Python/PyQt6 nfua-notepad (Find + Selection, 200% HiDPI)",
            "Rust nfua-notepad-rs 1:1 (Inline Find + Selection, 200% HiDPI)",
        )

        results = {
            "display": disp,
            "scale": "200% (3840x2160, QT_SCREEN_SCALE_FACTORS=2)",
            "python_reference": {
                "active_rss_mb": py_rss,
                "active_pss_mb": py_pss,
                "cold_start_ms_runs": py_cold_runs,
                "cold_start_p50_ms": py_cold_p50,
            },
            "rust_1to1": {
                "active_rss_mb": rs_rss,
                "active_pss_mb": rs_pss,
                "cold_start_ms_runs": rs_cold_runs,
                "cold_start_p50_ms": rs_cold_p50,
                "binary_size_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
            },
            "speedup": {
                "rss_reduction_x": round(py_rss / max(rs_rss, 0.1), 2),
                "cold_start_speedup_x": round(py_cold_p50 / max(rs_cold_p50, 0.1), 2)
                if py_cold_p50 > 0
                else 0.0,
            },
            "screenshots": [
                str(OUT_DIR / "compare_notepad_light.png"),
                str(OUT_DIR / "compare_notepad_dark.png"),
                str(OUT_DIR / "compare_notepad_find_select.png"),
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
