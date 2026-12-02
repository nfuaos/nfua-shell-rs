#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + wake-to-paint benchmark:
Python/PyQt6 `nfua-settings --project` (left) vs Rust `nfua-project-rs` (right)
at 200% HiDPI (3840x2160, 720x2160 right-edge flyout pane).

Strictly isolated on private Xvfb display :290..:294 with prlimit --core=1:1,
mock xrandr (never mutates real displays), and temp HOME/XDG_RUNTIME_DIR.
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
RUST_BIN = ROOT / "target/release/nfua-project-rs"
PY_RUN = ROOT.parent / "nfua-settings/run.py"
OUT_DIR = ROOT / "bench/out/project_1to1"

MOCK_XRANDR_SCRIPT = """#!/usr/bin/env python3
import os
mode = os.environ.get("MOCK_XRANDR_MODE", "two")
if mode == "one":
    print('''Screen 0: minimum 8 x 8, current 3840 x 2160, maximum 32767 x 32767
HDMI-0 connected primary 3840x2160+0+0 (0x1b7) normal (normal left inverted right x axis y axis) 708mm x 398mm
  3840x2160 (0x1b7) 1488.000MHz +HSync +VSync *current +preferred
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 372.00KHz
        v: height 2160 start 2163 end 2168 total 2325           clock 160.00Hz
  3840x2160 (0x1b8) 1116.000MHz +HSync +VSync
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 279.00KHz
        v: height 2160 start 2163 end 2168 total 2325           clock 120.00Hz
  3840x2160 (0x1b9) 594.000MHz +HSync +VSync
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 135.00KHz
        v: height 2160 start 2163 end 2168 total 2250           clock 60.00Hz
''')
else:
    print('''Screen 0: minimum 8 x 8, current 3840 x 2160, maximum 32767 x 32767
HDMI-0 connected primary 3840x2160+0+0 (0x1b7) normal (normal left inverted right x axis y axis) 708mm x 398mm
  3840x2160 (0x1b7) 1488.000MHz +HSync +VSync *current +preferred
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 372.00KHz
        v: height 2160 start 2163 end 2168 total 2325           clock 160.00Hz
  3840x2160 (0x1b8) 1116.000MHz +HSync +VSync
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 279.00KHz
        v: height 2160 start 2163 end 2168 total 2325           clock 120.00Hz
  3840x2160 (0x1b9) 594.000MHz +HSync +VSync
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 135.00KHz
        v: height 2160 start 2163 end 2168 total 2250           clock 60.00Hz
DP-0 connected (normal left inverted right x axis y axis) 527mm x 296mm
  1920x1080 (0x1ba) 148.500MHz +HSync +VSync +preferred
        h: width  1920 start 2008 end 2052 total 2200 skew    0 clock 67.50KHz
        v: height 1080 start 1084 end 1089 total 1125           clock 60.00Hz
''')
"""


def read_mem_mb(pid: int) -> tuple[float, float, float]:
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
    return (
        round(rss_kb / 1024.0, 2),
        round(pss_kb / 1024.0, 2),
        round(hwm_kb / 1024.0, 2),
    )


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(290, 295):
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
                "-nolisten",
                "tcp",
                "-noreset",
            ],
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
    raise RuntimeError("No free Xvfb display in :290..:294")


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
                proc.wait(timeout=1.5)
            except Exception:
                pass


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(str(sock_path))
        s.sendall((cmd + "\n").encode())
        data = b""
        while not data.endswith(b"\n"):
            chunk = s.recv(4096)
            if not chunk:
                break
            data += chunk
        return data.decode("utf-8", "replace").strip()
    finally:
        s.close()


def wait_sock(sock_path: Path, proc: subprocess.Popen) -> float:
    t0 = time.perf_counter()
    dl = t0 + 6.0
    while time.perf_counter() < dl:
        if proc.poll() is not None:
            raise RuntimeError(f"process exited early ({proc.returncode})")
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING", 0.5).startswith(("PONG", "OK")):
                    return round((time.perf_counter() - t0) * 1000.0, 2)
            except OSError:
                pass
        time.sleep(0.01)
    raise TimeoutError(f"Socket never became ready: {sock_path}")


def make_env(
    display: str,
    tmp: Path,
    fake_bin: Path,
    theme: str,
    xr_mode: str,
    sock: Path,
) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/settings").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    return {
        "PATH": f"{fake_bin}:{os.environ.get('PATH', '/usr/bin:/bin')}",
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_SETTINGS_PROJECT_SERVER": str(sock),
        "NFUA_PROJECT_XRANDR": str(fake_bin / "xrandr"),
        "NFUA_PROJECT_TEST": "1",
        "NFUA_PROJECT_DRYRUN": "1",
        "MOCK_XRANDR_MODE": xr_mode,
    }


def grab_flyout_crop(display: str, out_png: Path) -> None:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); scr = app.primaryScreen(); "
            "pm = scr.grabWindow(0, 3840-720, 0, 720, 2160); pm.save(sys.argv[1])",
            str(out_png),
        ],
        env={
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": display,
            "QT_QPA_PLATFORM": "xcb",
        },
        check=True,
    )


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
        font = ImageFont.truetype(
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 20
        )
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 14), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + l_im.width, 14), right_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(l_im, (pad, hdr))
    canvas.paste(r_im, (pad * 2 + l_im.width, hdr))
    canvas.save(out_path)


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

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-project-"))
    fake_bin = tmp / "bin"
    fake_bin.mkdir(parents=True, exist_ok=True)
    fake_xr = fake_bin / "xrandr"
    fake_xr.write_text(MOCK_XRANDR_SCRIPT)
    fake_xr.chmod(0o755)

    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        # ------------------------------------------------------------------
        # 1. Cold-start (resident ready ms): 5 runs Rust, 3 runs Python
        # ------------------------------------------------------------------
        rs_cold: list[float] = []
        for idx in range(5):
            sub = tmp / f"rs_cold_{idx}"
            sock = sub / "rt/proj.sock"
            env = make_env(disp, sub, fake_bin, "dark", "two", sock)
            p = subprocess.Popen(
                ["prlimit", "--core=1:1", str(RUST_BIN), "--resident"],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(p)
            ms = wait_sock(sock, p)
            rs_cold.append(ms)
            ask_sock(sock, "QUIT")
            reap(p)

        py_cold: list[float] = []
        for idx in range(3):
            sub = tmp / f"py_cold_{idx}"
            sock = sub / "rt/proj.sock"
            env = make_env(disp, sub, fake_bin, "dark", "two", sock)
            p = subprocess.Popen(
                [
                    "prlimit",
                    "--core=1:1",
                    "python3",
                    str(PY_RUN),
                    "--project",
                    "--resident",
                    "--in-unit",
                ],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(p)
            ms = wait_sock(sock, p)
            py_cold.append(ms)
            ask_sock(sock, "QUIT")
            reap(p)

        # ------------------------------------------------------------------
        # 2. Rust resident idle RSS/PSS/Peak, wake-to-paint latency, Dark/Light/One shots
        # ------------------------------------------------------------------
        sub_rs = tmp / "rs_live"
        sock_rs = sub_rs / "rt/proj.sock"
        env_rs = make_env(disp, sub_rs, fake_bin, "dark", "two", sock_rs)
        rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--resident"],
            env=env_rs,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(rs)
        wait_sock(sock_rs, rs)
        time.sleep(0.35)
        rs_idle_rss, rs_idle_pss, rs_idle_peak = read_mem_mb(rs.pid)

        rs_wake_ipc_ms: list[float] = []
        rs_open_ms: list[float] = []
        for _ in range(12):
            t0 = time.perf_counter()
            ask_sock(sock_rs, "SHOW")
            rs_wake_ipc_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))
            st = json.loads(ask_sock(sock_rs, "STATUS"))
            rs_open_ms.append(float(st.get("open_ms", 0.0)))
            ask_sock(sock_rs, "HIDE")
            time.sleep(0.02)

        # Post-hide RSS after SHM release + malloc_trim(0)
        time.sleep(0.2)
        rs_post_hide_rss, rs_post_hide_pss, rs_peak_rss = read_mem_mb(rs.pid)
        st_hidden = json.loads(ask_sock(sock_rs, "STATUS"))
        rs_hidden_shm = int(st_hidden.get("shm_bytes", -1))

        # Capture Dark + Light (2 displays)
        ask_sock(sock_rs, "SHOW")
        time.sleep(0.1)
        ask_sock(sock_rs, f"SHOT {raw_dir / 'rs_dark.png'}")
        ask_sock(sock_rs, "THEME light")
        time.sleep(0.08)
        ask_sock(sock_rs, f"SHOT {raw_dir / 'rs_light.png'}")
        ask_sock(sock_rs, "QUIT")
        reap(rs)

        # Capture 1-display Dark (Rust standalone --shot)
        sub_rs1 = tmp / "rs_one"
        env_rs1 = make_env(disp, sub_rs1, fake_bin, "dark", "one", sub_rs1 / "rt/p.sock")
        subprocess.run(
            [
                "prlimit",
                "--core=1:1",
                str(RUST_BIN),
                "--standalone",
                "--dry-run",
                "--shot",
                str(raw_dir / "rs_one.png"),
            ],
            env=env_rs1,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )

        # ------------------------------------------------------------------
        # 3. Python reference resident RSS/PSS/Peak, wake latency, Dark/Light/One shots
        # ------------------------------------------------------------------
        py_idle_rss = py_idle_pss = py_peak_rss = 0.0
        py_wake_ipc_ms: list[float] = []

        for tag, theme, xr_mode in [
            ("dark", "dark", "two"),
            ("light", "light", "two"),
            ("one", "dark", "one"),
        ]:
            sub_py = tmp / f"py_{tag}"
            sock_py = sub_py / "rt/proj.sock"
            env_py = make_env(disp, sub_py, fake_bin, theme, xr_mode, sock_py)
            py = subprocess.Popen(
                [
                    "prlimit",
                    "--core=1:1",
                    "python3",
                    str(PY_RUN),
                    "--project",
                    "--resident",
                    "--in-unit",
                ],
                env=env_py,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(py)
            wait_sock(sock_py, py)
            time.sleep(0.45)
            if tag == "dark":
                py_idle_rss, py_idle_pss, _ = read_mem_mb(py.pid)
                for _ in range(8):
                    t0 = time.perf_counter()
                    ask_sock(sock_py, "SHOW")
                    py_wake_ipc_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))
                    time.sleep(0.05)
                # Restart clean to grab initial tile-0 selected screenshot
                ask_sock(sock_py, "QUIT")
                reap(py)
                py = subprocess.Popen(
                    [
                        "prlimit",
                        "--core=1:1",
                        "python3",
                        str(PY_RUN),
                        "--project",
                        "--resident",
                        "--in-unit",
                    ],
                    env=env_py,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                procs.append(py)
                wait_sock(sock_py, py)
                time.sleep(0.45)

            ask_sock(sock_py, "SHOW")
            time.sleep(0.4)
            if tag == "dark":
                _, _, py_peak_rss = read_mem_mb(py.pid)
            grab_flyout_crop(disp, raw_dir / f"py_{tag}.png")
            ask_sock(sock_py, "QUIT")
            reap(py)

        # ------------------------------------------------------------------
        # 4. Compose Side-by-Side 200% HiDPI Proofs & Write results.json
        # ------------------------------------------------------------------
        rs_open_p50 = pct(rs_open_ms, 0.50)
        rs_open_p95 = pct(rs_open_ms, 0.95)
        py_cold_p50 = pct(py_cold, 0.50)
        rs_cold_p50 = pct(rs_cold, 0.50)

        compose_side_by_side(
            raw_dir / "py_dark.png",
            raw_dir / "rs_dark.png",
            OUT_DIR / "compare_project_dark.png",
            f"Python/Qt6 nfua-settings --project (Dark — {py_idle_rss:.1f} MB RSS)",
            f"Rust nfua-project-rs 1:1 (Dark — {rs_idle_rss:.1f} MB RSS, {rs_open_p50:.2f} ms)",
        )
        compose_side_by_side(
            raw_dir / "py_light.png",
            raw_dir / "rs_light.png",
            OUT_DIR / "compare_project_light.png",
            f"Python/Qt6 nfua-settings --project (Light — {py_idle_rss:.1f} MB RSS)",
            f"Rust nfua-project-rs 1:1 (Light — {rs_idle_rss:.1f} MB RSS, {rs_open_p50:.2f} ms)",
        )
        compose_side_by_side(
            raw_dir / "py_one.png",
            raw_dir / "rs_one.png",
            OUT_DIR / "compare_project_one_display.png",
            "Python/Qt6 nfua-settings --project (1 Display + Detect)",
            "Rust nfua-project-rs 1:1 (1 Display + Detect)",
        )

        results = {
            "display": disp,
            "scale": "200% (3840x2160, QT_SCREEN_SCALE_FACTORS=2)",
            "python_reference": {
                "idle_rss_mb": py_idle_rss,
                "idle_pss_mb": py_idle_pss,
                "peak_rss_mb": py_peak_rss,
                "cold_start_ms_runs": py_cold,
                "cold_start_p50_ms": py_cold_p50,
                "cold_start_p95_ms": pct(py_cold, 0.95),
                "wake_ipc_p50_ms": pct(py_wake_ipc_ms, 0.50),
                "wake_ipc_p95_ms": pct(py_wake_ipc_ms, 0.95),
            },
            "rust_1to1": {
                "idle_rss_mb": rs_idle_rss,
                "idle_pss_mb": rs_idle_pss,
                "post_hide_rss_mb": rs_post_hide_rss,
                "post_hide_pss_mb": rs_post_hide_pss,
                "hidden_shm_bytes": rs_hidden_shm,
                "peak_rss_mb": rs_peak_rss,
                "cold_start_ms_runs": rs_cold,
                "cold_start_p50_ms": rs_cold_p50,
                "cold_start_p95_ms": pct(rs_cold, 0.95),
                "wake_to_paint_p50_ms": rs_open_p50,
                "wake_to_paint_p95_ms": rs_open_p95,
                "wake_ipc_p50_ms": pct(rs_wake_ipc_ms, 0.50),
                "wake_ipc_p95_ms": pct(rs_wake_ipc_ms, 0.95),
                "binary_size_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
            },
            "speedup": {
                "idle_rss_reduction_x": round(py_idle_rss / max(rs_idle_rss, 0.1), 2),
                "idle_pss_reduction_x": round(py_idle_pss / max(rs_idle_pss, 0.1), 2),
                "cold_start_speedup_x": round(py_cold_p50 / max(rs_cold_p50, 0.1), 2),
            },
            "screenshots": [
                str(OUT_DIR / "compare_project_dark.png"),
                str(OUT_DIR / "compare_project_light.png"),
                str(OUT_DIR / "compare_project_one_display.png"),
            ],
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        for p in reversed(procs):
            reap(p)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)
        # Verify zero leftover Xvfb on our display
        dnum = disp.lstrip(":")
        assert not Path(f"/tmp/.X{dnum}-lock").exists(), f"Leftover Xvfb lock on {disp}"


if __name__ == "__main__":
    main()
