#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + wake-to-paint benchmark:
Python/PyQt6 `nfua-cad` (left) vs Rust `nfua-cad-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :260..:264 with prlimit --core=1:1.
Never touches :0 or live user configs.
"""

from __future__ import annotations

import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-cad-rs"
PY_SRC = ROOT.parent / "nfua-cad"
PY_RUN = PY_SRC / "run.py"
OUT_DIR = ROOT / "bench/out/cad_1to1"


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


def verify_proc_display(pid: int, display: str) -> bool:
    try:
        raw = Path(f"/proc/{pid}/environ").read_bytes()
        return f"DISPLAY={display}".encode() in raw or display.encode() in Path(
            f"/proc/{pid}/cmdline"
        ).read_bytes()
    except OSError:
        return False


def reap(proc: subprocess.Popen | None, display: str | None = None) -> None:
    if proc is None:
        return
    if proc.poll() is None:
        if display is not None and not verify_proc_display(proc.pid, display):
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


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(260, 265):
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
        dl = time.monotonic() + 3.0
        while time.monotonic() < dl:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.025)
        reap(p)
    raise RuntimeError("No free Xvfb display in :260..:264")


def make_env(display: str, tmp: Path, theme: str, sock: Path) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/cad").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    os.chmod(rt, 0o700)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/cad/config.json").write_text(
        json.dumps(
            {
                "theme": theme,
                "ping_ms": 200,
                "not_responding_s": 1,
                "grab_settle_ms": 100,
                "show_footer_limits": True,
                "end_wait_ms": 2000,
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
        "QT_SCALE_FACTOR": "2",
        "QT_SCREEN_SCALE_FACTORS": "2",
        "NFUA_CAD_SCALE": "2",
        "NFUA_CAD_SERVER": str(sock),
        "NFUA_CAD_CONFIG": str(cfg / "nfua/cad/config.json"),
        "NFUA_CAD_TEST": "1",
        "NFUA_CAD_LOCKED": "0",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
    }


def ask_sock(sock_path: Path, cmd: str, timeout: float = 4.0) -> str:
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
    dl = t0 + timeout
    while time.perf_counter() < dl:
        if sock_path.exists():
            try:
                r = ask_sock(sock_path, "PING", timeout=1.0)
                if r.startswith("OK") or r == "PONG":
                    return (time.perf_counter() - t0) * 1000.0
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
            "app = QApplication([]); scr = app.primaryScreen(); "
            "pm = scr.grabWindow(0); pm.save(sys.argv[1])",
            str(out_png),
        ],
        env={
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": display,
            "QT_QPA_PLATFORM": "xcb",
            "QT_NO_XDG_DESKTOP_PORTAL": "1",
        },
        check=True,
    )


def spawn_hung_game(display: str, grab: bool = False) -> subprocess.Popen:
    """Spawn a minimal X11 client window that advertises _NET_WM_PING, WM_STATE=1,
    full-screen geometry, and intentionally never answers pings (optionally grabbing kbd+ptr)."""
    code = r"""
import ctypes, os, signal, struct, sys, time
X11 = ctypes.CDLL("libX11.so.6")
X11.XOpenDisplay.restype = ctypes.c_void_p
X11.XOpenDisplay.argtypes = [ctypes.c_char_p]
X11.XDefaultScreen.argtypes = [ctypes.c_void_p]
X11.XRootWindow.restype = ctypes.c_ulong
X11.XRootWindow.argtypes = [ctypes.c_void_p, ctypes.c_int]
X11.XCreateSimpleWindow.restype = ctypes.c_ulong
X11.XCreateSimpleWindow.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
    ctypes.c_uint, ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_ulong,
]
X11.XInternAtom.restype = ctypes.c_ulong
X11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
X11.XChangeProperty.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong,
    ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_int,
]
X11.XMapWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
X11.XGrabKeyboard.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
X11.XGrabPointer.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_uint, ctypes.c_int, ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
X11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]

d = X11.XOpenDisplay(os.environ["DISPLAY"].encode())
scr = X11.XDefaultScreen(d)
root = X11.XRootWindow(d, scr)
w = X11.XCreateSimpleWindow(d, root, 0, 0, 3840, 2160, 0, 0, 0x101820)

XA_ATOM = 4
XA_CARDINAL = 6
XA_STRING = 31
XA_WINDOW = 33
PropModeReplace = 0

def atom(n): return X11.XInternAtom(d, n.encode(), 0)

wm_state = atom("WM_STATE")
wm_prot = atom("WM_PROTOCOLS")
net_ping = atom("_NET_WM_PING")
net_pid = atom("_NET_WM_PID")
net_name = atom("_NET_WM_NAME")
utf8 = atom("UTF8_STRING")
wm_name = atom("WM_NAME")
wm_class = atom("WM_CLASS")
net_clients = atom("_NET_CLIENT_LIST")
net_stack = atom("_NET_CLIENT_LIST_STACKING")
net_active = atom("_NET_ACTIVE_WINDOW")

arr2 = (ctypes.c_ulong * 2)(1, 0)
X11.XChangeProperty(d, w, wm_state, wm_state, 32, PropModeReplace, arr2, 2)
arr1 = (ctypes.c_ulong * 1)(net_ping)
X11.XChangeProperty(d, w, wm_prot, XA_ATOM, 32, PropModeReplace, arr1, 1)
pid1 = (ctypes.c_ulong * 1)(os.getpid())
X11.XChangeProperty(d, w, net_pid, XA_CARDINAL, 32, PropModeReplace, pid1, 1)
title = b"Hung Game"
X11.XChangeProperty(d, w, net_name, utf8, 8, PropModeReplace, title, len(title))
X11.XChangeProperty(d, w, wm_name, XA_STRING, 8, PropModeReplace, title, len(title))
cls = b"hunggame\x00HungGame\x00"
X11.XChangeProperty(d, w, wm_class, XA_STRING, 8, PropModeReplace, cls, len(cls))
w1 = (ctypes.c_ulong * 1)(w)
X11.XChangeProperty(d, root, net_clients, XA_WINDOW, 32, PropModeReplace, w1, 1)
X11.XChangeProperty(d, root, net_stack, XA_WINDOW, 32, PropModeReplace, w1, 1)
X11.XChangeProperty(d, root, net_active, XA_WINDOW, 32, PropModeReplace, w1, 1)
X11.XMapWindow(d, w)
X11.XSync(d, 0)
if sys.argv[1] == "1":
    X11.XGrabKeyboard(d, w, 0, 1, 1, 0)
    X11.XGrabPointer(d, w, 0, 0x1c, 1, 1, 0, 0, 0)
    X11.XSync(d, 0)
print("READY", w, flush=True)
while True:
    time.sleep(1.0)
"""
    p = subprocess.Popen(
        ["prlimit", "--core=1:1", "python3", "-c", code, "1" if grab else "0"],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display},
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    assert p.stdout is not None
    line = p.stdout.readline().strip()
    if not line.startswith("READY"):
        reap(p, display)
        raise RuntimeError(f"hung_game helper failed to start: {line!r}")
    return p


def compose_grid(
    rows: list[tuple[Path, str, Path, str]], out_path: Path, half_scale: bool = True
) -> None:
    """Compose rows of (left_img, left_lbl, right_img, right_lbl) cleanly."""
    pad = 20
    hdr = 44
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 22)
    except OSError:
        font = ImageFont.load_default()

    loaded = []
    for lp, ll, rp, rl in rows:
        li = Image.open(lp).convert("RGB")
        ri = Image.open(rp).convert("RGB")
        if half_scale:
            li = li.resize((li.width // 2, li.height // 2), Image.Resampling.LANCZOS)
            ri = ri.resize((ri.width // 2, ri.height // 2), Image.Resampling.LANCZOS)
        loaded.append((li, ll, ri, rl))

    cell_w = max(max(li.width, ri.width) for li, _, ri, _ in loaded)
    cell_h = max(max(li.height, ri.height) for li, _, ri, _ in loaded)
    total_w = cell_w * 2 + pad * 3
    total_h = len(loaded) * (cell_h + hdr + pad) + pad
    canvas = Image.new("RGB", (total_w, total_h), (18, 20, 24))
    draw = ImageDraw.Draw(canvas)

    y = pad
    for li, ll, ri, rl in loaded:
        draw.text((pad, y + 8), ll, fill=(235, 238, 245), font=font)
        draw.text((pad * 2 + cell_w, y + 8), rl, fill=(90, 215, 255), font=font)
        canvas.paste(li, (pad, y + hdr))
        canvas.paste(ri, (pad * 2 + cell_w, y + hdr))
        y += hdr + cell_h + pad

    canvas.save(out_path)


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * p))))
    return round(s[idx], 2)


def bench_daemon(
    kind: str, disp: str, tmp: Path, theme: str, show_cycles: int = 7
) -> dict:
    sock = tmp / f"{kind}-{theme}.sock"
    env = make_env(disp, tmp / f"env-{kind}-{theme}", theme, sock)
    argv = (
        ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"]
        if kind == "rust"
        else ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--daemon"]
    )
    t0 = time.perf_counter()
    p = subprocess.Popen(
        argv, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    )
    try:
        cold_ms = wait_sock(sock, timeout=10.0)
        # Warm-up show/hide
        ask_sock(sock, "SHOW cli")
        ask_sock(sock, "HIDE")
        time.sleep(0.15)
        idle_rss, idle_pss, _ = read_mem_mb(p.pid)

        show_ms_list = []
        peak_hwm = 0.0
        for _ in range(show_cycles):
            ts = time.perf_counter()
            rep = ask_sock(sock, "SHOW cli")
            wall_ms = (time.perf_counter() - ts) * 1000.0
            if not rep.startswith("OK shown"):
                raise RuntimeError(f"{kind} SHOW failed: {rep}")
            show_ms_list.append(round(wall_ms, 2))
            _, _, hwm = read_mem_mb(p.pid)
            peak_hwm = max(peak_hwm, hwm)
            ask_sock(sock, "HIDE")
            time.sleep(0.05)

        time.sleep(0.2)
        idle_after_rss, idle_after_pss, hwm_final = read_mem_mb(p.pid)
        peak_hwm = max(peak_hwm, hwm_final)
        ask_sock(sock, "QUIT")
        p.wait(timeout=3.0)
        return {
            "cold_start_ms": round(cold_ms, 2),
            "idle_rss_mb": idle_after_rss,
            "idle_pss_mb": idle_after_pss,
            "idle_initial_rss_mb": idle_rss,
            "idle_initial_pss_mb": idle_pss,
            "peak_rss_mb": peak_hwm,
            "wake_p50_ms": pct(show_ms_list, 0.50),
            "wake_p95_ms": pct(show_ms_list, 0.95),
            "wake_samples_ms": show_ms_list,
        }
    finally:
        reap(p, disp)


def capture_shots_for(
    kind: str, disp: str, tmp: Path, raw_dir: Path
) -> dict[str, Path]:
    paths: dict[str, Path] = {}
    for theme in ("dark", "light"):
        sock = tmp / f"cap-{kind}-{theme}.sock"
        env = make_env(disp, tmp / f"cap-env-{kind}-{theme}", theme, sock)
        argv = (
            ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"]
            if kind == "rust"
            else ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--daemon"]
        )
        p = subprocess.Popen(
            argv,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_sock(sock, timeout=10.0)
            # 1. Clean main screen
            ask_sock(sock, "SHOW cli")
            time.sleep(0.15)
            out_main = raw_dir / f"{kind}_main_{theme}.png"
            grab_root(disp, out_main)
            paths[f"main_{theme}"] = out_main

            # 2. Troubleshoot page
            ask_sock(sock, "KEY troubleshoot")
            time.sleep(0.12)
            out_ts = raw_dir / f"{kind}_troubleshoot_{theme}.png"
            grab_root(disp, out_ts)
            paths[f"troubleshoot_{theme}"] = out_ts

            # 3. Power menu open (dark)
            if theme == "dark":
                ask_sock(sock, "KEY back")
                time.sleep(0.08)
                ask_sock(sock, "KEY power")
                time.sleep(0.12)
                out_pw = raw_dir / f"{kind}_power_dark.png"
                grab_root(disp, out_pw)
                paths["power_dark"] = out_pw

            ask_sock(sock, "HIDE")
            ask_sock(sock, "QUIT")
            p.wait(timeout=3.0)
        finally:
            reap(p, disp)

    # 4. Live grabbing hung fullscreen game -> Raw mode + Not responding panel (Dark)
    game = spawn_hung_game(disp, grab=True)
    sock = tmp / f"cap-{kind}-raw.sock"
    env = make_env(disp, tmp / f"cap-env-{kind}-raw", "dark", sock)
    argv = (
        ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"]
        if kind == "rust"
        else ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--daemon"]
    )
    p = subprocess.Popen(
        argv,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_sock(sock, timeout=10.0)
        ask_sock(sock, "SHOW keys")
        # Wait for grab_settle_ms (100ms) + not_responding_s (1s) + 1 ping round
        time.sleep(1.8)
        out_raw = raw_dir / f"{kind}_raw_hung_dark.png"
        grab_root(disp, out_raw)
        paths["raw_hung_dark"] = out_raw
        ask_sock(sock, "HIDE")
        ask_sock(sock, "QUIT")
        p.wait(timeout=3.0)
    finally:
        reap(p, disp)
        reap(game, disp)

    return paths


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_RUN.exists():
        raise SystemExit(f"Python reference not found: {PY_RUN}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-cad-"))
    disp, xvfb = start_xvfb()
    try:
        py_perf = bench_daemon("python", disp, tmp, "dark", show_cycles=7)
        rs_perf = bench_daemon("rust", disp, tmp, "dark", show_cycles=7)

        py_shots = capture_shots_for("python", disp, tmp, raw_dir)
        rs_shots = capture_shots_for("rust", disp, tmp, raw_dir)

        compose_grid(
            [
                (
                    py_shots["main_dark"],
                    "Python nfua-cad (Dark 200% HiDPI)",
                    rs_shots["main_dark"],
                    "Rust nfua-cad-rs (Dark 200% HiDPI)",
                ),
                (
                    py_shots["main_light"],
                    "Python nfua-cad (Light 200% HiDPI)",
                    rs_shots["main_light"],
                    "Rust nfua-cad-rs (Light 200% HiDPI)",
                ),
            ],
            OUT_DIR / "compare_cad_main.png",
        )

        compose_grid(
            [
                (
                    py_shots["troubleshoot_dark"],
                    "Python nfua-cad Troubleshoot (Dark)",
                    rs_shots["troubleshoot_dark"],
                    "Rust nfua-cad-rs Troubleshoot (Dark)",
                ),
                (
                    py_shots["troubleshoot_light"],
                    "Python nfua-cad Troubleshoot (Light)",
                    rs_shots["troubleshoot_light"],
                    "Rust nfua-cad-rs Troubleshoot (Light)",
                ),
            ],
            OUT_DIR / "compare_cad_troubleshoot.png",
        )

        compose_grid(
            [
                (
                    py_shots["raw_hung_dark"],
                    "Python nfua-cad Raw Mode + Hung Game (Dark)",
                    rs_shots["raw_hung_dark"],
                    "Rust nfua-cad-rs Raw Mode + Hung Game (Dark)",
                ),
                (
                    py_shots["power_dark"],
                    "Python nfua-cad Power Menu (Dark)",
                    rs_shots["power_dark"],
                    "Rust nfua-cad-rs Power Menu (Dark)",
                ),
            ],
            OUT_DIR / "compare_cad_raw_power.png",
        )

        bin_kb = round(RUST_BIN.stat().st_size / 1024.0, 1)
        results = {
            "display": disp,
            "resolution": "3840x2160",
            "scale": 2.0,
            "rust_binary_kb": bin_kb,
            "python": py_perf,
            "rust": rs_perf,
            "speedup": {
                "idle_rss_ratio": round(py_perf["idle_rss_mb"] / max(rs_perf["idle_rss_mb"], 0.1), 2),
                "idle_pss_ratio": round(py_perf["idle_pss_mb"] / max(rs_perf["idle_pss_mb"], 0.1), 2),
                "cold_start_ratio": round(
                    py_perf["cold_start_ms"] / max(rs_perf["cold_start_ms"], 0.1), 2
                ),
                "wake_p50_ratio": round(
                    py_perf["wake_p50_ms"] / max(rs_perf["wake_p50_ms"], 0.1), 2
                ),
            },
            "screenshots": {
                "main": str(OUT_DIR / "compare_cad_main.png"),
                "troubleshoot": str(OUT_DIR / "compare_cad_troubleshoot.png"),
                "raw_power": str(OUT_DIR / "compare_cad_raw_power.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        reap(xvfb, disp)
        shutil.rmtree(tmp, ignore_errors=True)
        # Assert zero leftover Xvfb on our display
        leftover = subprocess.run(
            ["pgrep", "-af", f"Xvfb {disp}"], capture_output=True, text=True
        )
        if leftover.stdout.strip():
            raise RuntimeError(f"Leftover Xvfb detected: {leftover.stdout}")


if __name__ == "__main__":
    main()
