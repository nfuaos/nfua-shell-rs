#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + latency benchmark:
Python/GTK3 `nfua-taskbar` vs Rust `nfua-taskbar-rs` at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :300..:304 with prlimit --core=1:1,
private dbus-daemon, xfwm4 --compositor=off, and isolated HOME/XDG_RUNTIME_DIR.
Never touches :0 or live user configs.
"""

from __future__ import annotations

import json
import os
import shutil
import signal
import socket
import statistics
import subprocess
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-taskbar-rs"
PY_SRC = ROOT.parent / "nfua-taskbar"
PY_MAIN = PY_SRC / "taskbar.py"
PY_FAKEWALL = PY_SRC / "tests/fakewall.py"
OUT_DIR = ROOT / "bench/out/taskbar_1to1"

R25_TOOLTIP_EXPECTED = "Window hidden — process still running"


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


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def proc_has_display(pid: int, display: str) -> bool:
    try:
        raw = Path(f"/proc/{pid}/environ").read_bytes()
        needle = f"DISPLAY={display}".encode()
        return needle in raw.split(b"\x00")
    except OSError:
        return False


def reap_proc(proc: subprocess.Popen | None, display: str | None = None) -> None:
    if proc is None:
        return
    if proc.poll() is not None:
        return
    if display is not None and not proc_has_display(proc.pid, display):
        # Still reap if it's our direct child (e.g. Xvfb / dbus-daemon)
        pass
    try:
        proc.terminate()
        proc.wait(timeout=1.5)
    except Exception:
        try:
            proc.kill()
            proc.wait(timeout=1.5)
        except Exception:
            pass


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(300, 305):
        lock = Path(f"/tmp/.X{d}-lock")
        sock = Path(f"/tmp/.X11-unix/X{d}")
        if lock.exists():
            try:
                lpid = int(lock.read_text().strip())
                if lpid > 0 and pid_alive(lpid):
                    continue
            except Exception:
                continue
            lock.unlink(missing_ok=True)
            sock.unlink(missing_ok=True)
        p = subprocess.Popen(
            [
                "prlimit",
                "--core=1:1",
                "--",
                "Xvfb",
                f":{d}",
                "-screen",
                "0",
                "3840x2160x24",
                "-dpi",
                "192",
                "-noreset",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 3.0
        while time.monotonic() < dl:
            if sock.exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.025)
        reap_proc(p)
    raise RuntimeError("No free Xvfb display in :300..:304")


def start_dbus(rt_dir: Path) -> tuple[str, subprocess.Popen]:
    r_fd, w_fd = os.pipe()
    p = subprocess.Popen(
        [
            "prlimit",
            "--core=1:1",
            "--",
            "dbus-daemon",
            "--session",
            "--nofork",
            f"--print-address={w_fd}",
        ],
        env={
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "XDG_RUNTIME_DIR": str(rt_dir),
            "HOME": str(rt_dir.parent / "home"),
        },
        pass_fds=(w_fd,),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    os.close(w_fd)
    addr = os.read(r_fd, 4096).decode().strip()
    os.close(r_fd)
    if not addr:
        reap_proc(p)
        raise RuntimeError("Failed to start private dbus-daemon")
    return addr, p


def make_env(
    display: str,
    dbus_addr: str,
    tmp: Path,
    theme: str,
    *,
    is_rust: bool,
) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/taskbar").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)

    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"}) + "\n"
    )
    (cfg / "nfua/shell/fonts.json").write_text(
        json.dumps({"smoothing": "off"}) + "\n"
    )
    # Create clean desktop entries in isolated XDG_DATA_HOME so Python & Rust resolve identical pinned apps
    apps_dir = home / ".local/share/applications"
    apps_dir.mkdir(parents=True, exist_ok=True)
    for app_id, name in [("nfua-explorer", "Files"), ("nfua-settings", "Settings")]:
        (apps_dir / f"{app_id}.desktop").write_text(
            f"[Desktop Entry]\nType=Application\nName={name}\nExec=true\nIcon={app_id}\n"
        )
    tb_cfg = {
        "style": "classic",
        "size": "normal",
        "edge": "bottom",
        "alignment": "left",
        "pinned": ["nfua-explorer", "nfua-settings"],
        "search": {"mode": "icon"},
        "tasks": {
            "pinned": ["nfua-explorer", "nfua-settings"],
            "show_task_view": True,
            "running_style": "line",
            "wall": True,
            "wall_grace_ms": 0,
        },
        "clock": {"show": True, "seconds": False},
        "tray": {"show_all": True},
        "layout": {"show": True},
        "volume": {"show": True},
        "network": {"show": True},
    }
    (cfg / "nfua/taskbar/config.json").write_text(json.dumps(tb_cfg, indent=2) + "\n")

    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "NFUA_HIDDEN_DISPLAY": display,
        "DBUS_SESSION_BUS_ADDRESS": dbus_addr,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "XDG_CURRENT_DESKTOP": "XFCE",
        "QT_QPA_PLATFORM": "xcb",
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "GDK_SCALE": "2",
        "GDK_DPI_SCALE": "1",
        "NFUA_TASKBAR_DRYRUN": "1",
        "NFUA_TASKBAR_CONFIG_DIR": str(cfg / "nfua/taskbar"),
        "NFUA_TASKBAR_SOCKET": str(rt / "tb.sock"),
        "NFUA_TASKBAR_GEOMETRY_FILE": str(rt / "geometry.json"),
        "NFUA_TASKBAR_LAYOUT_LABEL": "EN",
    }
    if is_rust:
        env["NFUA_TASKBAR_ICONS_DIR"] = str(PY_SRC / "icons")
    else:
        env["NFUA_TASKBAR_WALL_GRACE_MS"] = "0"
    return env


def ask_sock(sock_path: Path, line: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(str(sock_path))
        s.sendall((line + "\n").encode())
        buf = b""
        while not buf.endswith(b"\n"):
            chunk = s.recv(65536)
            if not chunk:
                break
            buf += chunk
        return buf.decode("utf-8", errors="replace").strip()
    finally:
        s.close()


def py_cli(env: dict[str, str], *args: str, timeout: float = 4.0) -> tuple[int, str]:
    r = subprocess.run(
        ["prlimit", "--core=1:1", "--", "python3", str(PY_MAIN), *args],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        timeout=timeout,
    )
    return r.returncode, r.stdout.strip()


def wait_py_ready(env: dict[str, str], timeout: float = 12.0) -> float:
    t0 = time.monotonic()
    dl = t0 + timeout
    while time.monotonic() < dl:
        try:
            rc, out = py_cli(env, "--status", timeout=2.0)
            if rc == 0 and out.startswith("{"):
                st = json.loads(out)
                if st.get("running"):
                    return (time.monotonic() - t0) * 1000.0
        except Exception:
            pass
        time.sleep(0.05)
    raise RuntimeError("Python nfua-taskbar did not report running=true")


def wait_pong(sock_path: Path, timeout: float = 8.0) -> float:
    t0 = time.monotonic()
    dl = t0 + timeout
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING", timeout=0.5) == "PONG":
                    return (time.monotonic() - t0) * 1000.0
            except OSError:
                pass
        time.sleep(0.015)
    raise RuntimeError(f"Taskbar did not respond to PING on {sock_path}")


def grab_screen_region(
    display: str, x: int, y: int, w: int, h: int, out_png: Path
) -> Image.Image:
    subprocess.run(
        [
            "prlimit",
            "--core=1:1",
            "--",
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); scr = app.primaryScreen(); "
            "pm = scr.grabWindow(0, int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])); "
            "pm.save(sys.argv[5])",
            str(x),
            str(y),
            str(w),
            str(h),
            str(out_png),
        ],
        env={
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": display,
            "QT_QPA_PLATFORM": "xcb",
            "QT_NO_XDG_DESKTOP_PORTAL": "1",
        },
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return Image.open(out_png).convert("RGB")


def spawn_fakewall_window(
    env: dict[str, str], title: str, wmclass: str = "WallFixture"
) -> subprocess.Popen:
    e = dict(env)
    e["NFUA_TASKBAR_WALL_TEST_TARGET"] = "1"
    return subprocess.Popen(
        [
            "prlimit",
            "--core=1:1",
            "--",
            "python3",
            str(PY_FAKEWALL),
            "--wmclass",
            wmclass,
            "--title",
            title,
        ],
        env=e,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = [
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf"
        if bold
        else "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"
        if bold
        else "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ]
    for p in candidates:
        if Path(p).exists():
            try:
                return ImageFont.truetype(p, size)
            except Exception:
                pass
    return ImageFont.load_default()


def build_theme_comparison(
    py_bar: Image.Image,
    rs_bar: Image.Image,
    theme_label: str,
    out_path: Path,
    py_mem: tuple[float, float, float],
    rs_mem: tuple[float, float, float],
) -> None:
    """Create crisp 200% HiDPI comparison sheet:
    1. Full-width overview (Python top vs Rust bottom, scaled to 1800px wide)
    2. Native 1:1 pixel Left Cluster (Start 3x3 sharp 90deg + Search + Task View + Pinned + Running)
    3. Native 1:1 pixel Right Cluster (Network + Volume + Layout + Clock + Action Center + Peek)
    """
    pad = 24
    sheet_w = 1848
    ov_w = sheet_w - 2 * pad
    ov_h = int(round(py_bar.height * (ov_w / py_bar.width)))  # ~38px
    left_w = 900
    right_w = 640
    bar_h = py_bar.height  # 80px native

    bg = (22, 24, 28) if theme_label == "Dark" else (238, 240, 244)
    fg = (240, 244, 248) if theme_label == "Dark" else (24, 28, 34)
    sub = (165, 174, 188) if theme_label == "Dark" else (85, 92, 104)
    accent = (0, 120, 215)

    f_title = load_font(22, bold=True)
    f_hdr = load_font(16, bold=True)
    f_sub = load_font(14, bold=False)

    total_h = (
        74  # top title
        + 26 + ov_h + 10 + 26 + ov_h + 26  # full-width overview
        + 28 + 24 + bar_h + 10 + 24 + bar_h + 28  # 1:1 left + right side-by-side
        + 24
    )
    canvas = Image.new("RGB", (sheet_w, total_h), bg)
    draw = ImageDraw.Draw(canvas)

    draw.text(
        (pad, 16),
        f"NFUA OS Taskbar 1:1 Parity ({theme_label} Theme, 200% HiDPI 3840x2160)",
        fill=fg,
        font=f_title,
    )
    draw.text(
        (pad, 46),
        f"Python/GTK3: {py_mem[0]:.1f} MB RSS ({py_mem[1]:.1f} MB PSS)   vs   "
        f"Rust/X11-SHM: {rs_mem[0]:.1f} MB RSS ({rs_mem[1]:.1f} MB PSS)",
        fill=sub,
        font=f_sub,
    )

    y = 78
    draw.text((pad, y), "Full-Width Overview (3840x80 scaled) — Python Reference (Top) vs Rust Release (Bottom)", fill=accent, font=f_hdr)
    y += 24
    py_ov = py_bar.resize((ov_w, ov_h), Image.Resampling.LANCZOS)
    rs_ov = rs_bar.resize((ov_w, ov_h), Image.Resampling.LANCZOS)
    canvas.paste(py_ov, (pad, y))
    draw.rectangle([pad - 1, y - 1, pad + ov_w, y + ov_h], outline=(90, 96, 108))
    y += ov_h + 12
    canvas.paste(rs_ov, (pad, y))
    draw.rectangle([pad - 1, y - 1, pad + ov_w, y + ov_h], outline=(90, 96, 108))
    y += ov_h + 28

    # Native 1:1 Left & Right clusters side by side!
    rx_col = pad + left_w + 48
    draw.text((pad, y), "1:1 Native Pixels — Left Cluster (Start 3x3 rx=0, Search, Task View, Tasks)", fill=accent, font=f_hdr)
    draw.text((rx_col, y), "1:1 Native Pixels — Right Cluster (Net, Vol, EN, Clock, AC, Peek)", fill=accent, font=f_hdr)
    y += 26

    py_left = py_bar.crop((0, 0, left_w, bar_h))
    rs_left = rs_bar.crop((0, 0, left_w, bar_h))
    py_right = py_bar.crop((py_bar.width - right_w, 0, py_bar.width, bar_h))
    rs_right = rs_bar.crop((rs_bar.width - right_w, 0, rs_bar.width, bar_h))

    draw.text((pad, y), "Python Reference (GTK3)", fill=sub, font=f_sub)
    draw.text((rx_col, y), "Python Reference (GTK3)", fill=sub, font=f_sub)
    y += 20
    canvas.paste(py_left, (pad, y))
    draw.rectangle([pad - 1, y - 1, pad + left_w, y + bar_h], outline=(90, 96, 108))
    canvas.paste(py_right, (rx_col, y))
    draw.rectangle([rx_col - 1, y - 1, rx_col + right_w, y + bar_h], outline=(90, 96, 108))
    y += bar_h + 14

    draw.text((pad, y), "Rust Release (nfua-taskbar-rs)", fill=sub, font=f_sub)
    draw.text((rx_col, y), "Rust Release (nfua-taskbar-rs)", fill=sub, font=f_sub)
    y += 20
    canvas.paste(rs_left, (pad, y))
    draw.rectangle([pad - 1, y - 1, pad + left_w, y + bar_h], outline=(0, 120, 215))
    canvas.paste(rs_right, (rx_col, y))
    draw.rectangle([rx_col - 1, y - 1, rx_col + right_w, y + bar_h], outline=(0, 120, 215))

    canvas.save(out_path)


def build_r25_comparison(
    py_r25_band: Image.Image,
    rs_r25_band: Image.Image,
    rs_r25_hover_band: Image.Image,
    rs_r25_light_band: Image.Image,
    winx_png: Image.Image | None,
    out_path: Path,
) -> None:
    """Create dedicated R25 Hidden-Process Wall + Win+X Power Menu proof PNG."""
    pad = 24
    left_w = 1040
    winx_w = winx_png.width if winx_png else 0
    sheet_w = max(left_w + 2 * pad + (winx_w + 36 if winx_png else 0), 1480)

    bg = (20, 22, 26)
    fg = (242, 245, 250)
    sub = (172, 180, 194)
    amber = (245, 158, 11)
    accent = (0, 120, 215)

    f_title = load_font(22, bold=True)
    f_hdr = load_font(16, bold=True)
    f_sub = load_font(14, bold=False)

    left_h = (
        80
        + 26 + py_r25_band.height + 18
        + 26 + rs_r25_band.height + 18
        + 26 + rs_r25_hover_band.height + 18
        + 26 + rs_r25_light_band.height + 28
    )
    right_h = 80 + 26 + (winx_png.height if winx_png else 0) + 28
    total_h = max(left_h, right_h)

    canvas = Image.new("RGB", (sheet_w, total_h), bg)
    draw = ImageDraw.Draw(canvas)

    draw.text(
        (pad, 16),
        "R25 Hidden-Process Wall (Orange Dot + Exact Hover Tooltip) & Win+X Power Menu (200% HiDPI)",
        fill=fg,
        font=f_title,
    )
    draw.text(
        (pad, 46),
        f'Withdrawn window with live PID -> 55% dimmed icon + crisp orange dot (#f59e0b/#b45309) + "{R25_TOOLTIP_EXPECTED}"',
        fill=amber,
        font=f_sub,
    )

    y = 84
    for label, img, bcol in [
        ("1. Python Reference (Dark) — R25 Withdrawn Button + Orange Dot Badge (1:1 native)", py_r25_band, (96, 102, 114)),
        ("2. Rust Release (Dark) — R25 Withdrawn Button + Orange Dot Badge (1:1 native)", rs_r25_band, accent),
        ('3. Rust Release (Dark) — Live Hover Tooltip: "Window hidden — process still running" (1:1 native)', rs_r25_hover_band, amber),
        ("4. Rust Release (Light) — R25 Withdrawn Button + Light Orange Dot (#b45309) (1:1 native)", rs_r25_light_band, accent),
    ]:
        draw.text((pad, y), label, fill=sub, font=f_hdr)
        y += 24
        crop = img.crop((0, 0, min(left_w, img.width), img.height))
        canvas.paste(crop, (pad, y))
        draw.rectangle([pad - 1, y - 1, pad + crop.width, y + crop.height], outline=bcol)
        y += crop.height + 18

    if winx_png is not None:
        wx = pad + left_w + 36
        wy = 84
        draw.text((wx, wy), "Rust Win+X Power Menu (Right-click Start)", fill=accent, font=f_hdr)
        wy += 24
        canvas.paste(winx_png, (wx, wy))
        draw.rectangle([wx - 1, wy - 1, wx + winx_png.width, wy + winx_png.height], outline=accent)

    canvas.save(out_path)


def run_side(
    kind: str,
    theme: str,
    display: str,
    *,
    capture_r25: bool = False,
    capture_winx: bool = False,
    measure_perf: bool = False,
) -> dict:
    """Run either 'python' or 'rust' taskbar in an isolated environment on `display`."""
    is_rust = kind == "rust"
    tmp = Path(tempfile.mkdtemp(prefix=f"nfua-rust-lab-ab-{kind}-{theme}-"))
    procs: list[subprocess.Popen] = []
    dbus_proc = None
    try:
        rt = tmp / "rt"
        rt.mkdir(parents=True, exist_ok=True)
        dbus_addr, dbus_proc = start_dbus(rt)
        env = make_env(display, dbus_addr, tmp, theme, is_rust=is_rust)
        sock = Path(env["NFUA_TASKBAR_SOCKET"])

        # Start xfwm4 --compositor=off so _NET_CLIENT_LIST / libwnck / EWMH work identically for both!
        wm = subprocess.Popen(
            ["prlimit", "--core=1:1", "--", "xfwm4", "--compositor=off"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(wm)
        time.sleep(0.45)

        # Spawn one real live app window so both taskbars render an active running button
        live_win = spawn_fakewall_window(env, "Live Sample Window", wmclass="LiveSampleApp")
        procs.append(live_win)
        time.sleep(0.35)

        # Spawn taskbar & measure cold start
        cmd = (
            ["prlimit", "--core=1:1", "--", str(RUST_BIN)]
            if is_rust
            else ["prlimit", "--core=1:1", "--", "python3", str(PY_MAIN)]
        )
        t_start = time.monotonic()
        tb = subprocess.Popen(
            cmd,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(tb)
        cold_ms = (
            wait_pong(sock, timeout=10.0)
            if is_rust
            else wait_py_ready(env, timeout=12.0)
        )
        # Wait until bar has settled & painted
        time.sleep(0.55)
        if is_rust:
            ask_sock(sock, "REFRESH_WINDOWS")
            time.sleep(0.15)
        cold_total_ms = round(cold_ms, 2)

        mem = read_mem_mb(tb.pid)
        lat_p50 = 0.0
        lat_p95 = 0.0
        if measure_perf:
            samples: list[float] = []
            for _ in range(15 if is_rust else 7):
                t0 = time.monotonic()
                if is_rust:
                    ask_sock(sock, "REFRESH_WINDOWS")
                else:
                    py_cli(env, "--refresh", timeout=3.0)
                samples.append((time.monotonic() - t0) * 1000.0)
                time.sleep(0.02)
            samples.sort()
            lat_p50 = round(statistics.median(samples), 3)
            lat_p95 = round(samples[int(0.95 * (len(samples) - 1))], 3)
            mem = read_mem_mb(tb.pid)

        # Capture full 3840x80 taskbar bar
        bar_img = grab_screen_region(display, 0, 2080, 3840, 80, tmp / "bar.png")

        if is_rust:
            status_raw = ask_sock(sock, "STATUS")
        else:
            _, status_raw = py_cli(env, "--status")
        status_obj = json.loads(status_raw) if status_raw.startswith("{") else {}

        r25_band = None
        r25_hover_band = None
        r25_status = None
        winx_img = None

        if capture_r25:
            # Spawn a second window (distinct WM_CLASS) and send SIGUSR1 so it withdraws while PID stays alive -> R25 Wall!
            fw = spawn_fakewall_window(env, "Hidden Game Process", wmclass="HiddenGameApp")
            procs.append(fw)
            time.sleep(0.45)
            if is_rust:
                ask_sock(sock, "REFRESH_WINDOWS")
                time.sleep(0.1)
            os.kill(fw.pid, signal.SIGUSR1)
            time.sleep(0.65)
            if is_rust:
                ask_sock(sock, "REFRESH_WINDOWS")
                time.sleep(0.15)
            r25_band = grab_screen_region(display, 0, 2080, 1200, 80, tmp / "r25.png")
            if is_rust:
                r25_raw = ask_sock(sock, "STATUS")
            else:
                _, r25_raw = py_cli(env, "--status")
            r25_status = json.loads(r25_raw) if r25_raw.startswith("{") else {}

            if is_rust:
                # Hover the withdrawn R25 button so the live MIT-SHM tooltip renders above the bar!
                btns = r25_status.get("buttons", [])
                w_idx = next((i for i, b in enumerate(btns) if b.get("withdrawn")), None)
                if w_idx is not None:
                    ask_sock(sock, f"HOVER_TASK {w_idx}")
                    time.sleep(0.25)
                    r25_hover_band = grab_screen_region(
                        display, 0, 2000, 1200, 160, tmp / "r25_hover.png"
                    )
                    r25_hover_st = json.loads(ask_sock(sock, "STATUS"))
                    r25_status["hover_tooltip_live"] = r25_hover_st.get("tooltip", {})
                    ask_sock(sock, "HIDE_POPUPS")

        if capture_winx and is_rust:
            wp = tmp / "winx.png"
            ask_sock(sock, f"WINX_SHOT {wp}")
            time.sleep(0.25)
            if wp.exists():
                winx_img = Image.open(wp).convert("RGB")

        try:
            if is_rust:
                ask_sock(sock, "QUIT", timeout=1.0)
            else:
                py_cli(env, "--quit", timeout=2.0)
        except Exception:
            pass
        time.sleep(0.15)

        return {
            "cold_start_ms": cold_total_ms,
            "idle_rss_mb": mem[0],
            "idle_pss_mb": mem[1],
            "peak_hwm_mb": mem[2],
            "wake_paint_p50_ms": lat_p50,
            "wake_paint_p95_ms": lat_p95,
            "bar_img": bar_img,
            "r25_band": r25_band,
            "r25_hover_band": r25_hover_band,
            "winx_img": winx_img,
            "status": status_obj,
            "r25_status": r25_status,
        }
    finally:
        for p in reversed(procs):
            reap_proc(p, display=display)
        reap_proc(dbus_proc)
        shutil.rmtree(tmp, ignore_errors=True)


def main() -> None:
    assert RUST_BIN.exists(), f"Release binary missing: {RUST_BIN}"
    assert PY_MAIN.exists(), f"Python reference missing: {PY_MAIN}"
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    display, xvfb = start_xvfb()
    try:
        print(f"[ab_taskbar_1to1] Using isolated Xvfb {display} (3840x2160 @ 200% HiDPI)")

        print("[1/4] Capturing & benchmarking Python Reference (Dark + R25 Wall)...")
        py_dark = run_side("python", "dark", display, capture_r25=True, measure_perf=True)

        print("[2/4] Capturing & benchmarking Rust Release (Dark + R25 Wall + Tooltip + Win+X)...")
        rs_dark = run_side(
            "rust",
            "dark",
            display,
            capture_r25=True,
            capture_winx=True,
            measure_perf=True,
        )

        print("[3/4] Capturing Python Reference (Light)...")
        py_light = run_side("python", "light", display)

        print("[4/4] Capturing Rust Release (Light + R25 Wall)...")
        rs_light = run_side("rust", "light", display, capture_r25=True)

        dark_png = OUT_DIR / "compare_taskbar_dark.png"
        light_png = OUT_DIR / "compare_taskbar_light.png"
        r25_png = OUT_DIR / "compare_taskbar_r25.png"

        build_theme_comparison(
            py_dark["bar_img"],
            rs_dark["bar_img"],
            "Dark",
            dark_png,
            (py_dark["idle_rss_mb"], py_dark["idle_pss_mb"], py_dark["peak_hwm_mb"]),
            (rs_dark["idle_rss_mb"], rs_dark["idle_pss_mb"], rs_dark["peak_hwm_mb"]),
        )
        build_theme_comparison(
            py_light["bar_img"],
            rs_light["bar_img"],
            "Light",
            light_png,
            (py_light["idle_rss_mb"], py_light["idle_pss_mb"], py_light["peak_hwm_mb"]),
            (rs_light["idle_rss_mb"], rs_light["idle_pss_mb"], rs_light["peak_hwm_mb"]),
        )
        build_r25_comparison(
            py_dark["r25_band"],
            rs_dark["r25_band"],
            rs_dark["r25_hover_band"],
            rs_light["r25_band"],
            rs_dark["winx_img"],
            r25_png,
        )

        bin_kb = round(RUST_BIN.stat().st_size / 1024.0, 1)
        rs_r25_tip = (rs_dark["r25_status"] or {}).get("hover_tooltip_live", {})
        rs_r25_btns = [
            b for b in (rs_dark["r25_status"] or {}).get("buttons", []) if b.get("withdrawn")
        ]

        results = {
            "pilot": "nfua-taskbar-rs",
            "hidpi": "200% (3840x2160)",
            "python": {
                "idle_rss_mb": py_dark["idle_rss_mb"],
                "idle_pss_mb": py_dark["idle_pss_mb"],
                "peak_hwm_mb": py_dark["peak_hwm_mb"],
                "cold_start_ms": py_dark["cold_start_ms"],
                "wake_paint_p50_ms": py_dark["wake_paint_p50_ms"],
                "wake_paint_p95_ms": py_dark["wake_paint_p95_ms"],
            },
            "rust": {
                "idle_rss_mb": rs_dark["idle_rss_mb"],
                "idle_pss_mb": rs_dark["idle_pss_mb"],
                "peak_hwm_mb": rs_dark["peak_hwm_mb"],
                "cold_start_ms": rs_dark["cold_start_ms"],
                "wake_paint_p50_ms": rs_dark["wake_paint_p50_ms"],
                "wake_paint_p95_ms": rs_dark["wake_paint_p95_ms"],
                "binary_size_kb": bin_kb,
            },
            "ratios": {
                "rss_reduction_x": round(py_dark["idle_rss_mb"] / max(rs_dark["idle_rss_mb"], 0.01), 2),
                "pss_reduction_x": round(py_dark["idle_pss_mb"] / max(rs_dark["idle_pss_mb"], 0.01), 2),
                "cold_start_speedup_x": round(py_dark["cold_start_ms"] / max(rs_dark["cold_start_ms"], 0.01), 2),
            },
            "parity_checks": {
                "rust_idle_rss_under_18mb": rs_dark["idle_rss_mb"] < 18.0,
                "r25_withdrawn_count": len(rs_r25_btns),
                "r25_wall_dot": rs_r25_btns[0].get("wall_dot") if rs_r25_btns else None,
                "r25_live_tooltip_visible": rs_r25_tip.get("visible"),
                "r25_live_tooltip_text": rs_r25_tip.get("text"),
                "r25_tooltip_exact_match": rs_r25_tip.get("text") == R25_TOOLTIP_EXPECTED,
                "rust_parts": (rs_dark["status"] or {}).get("parts", {}),
            },
            "artifacts": {
                "dark": str(dark_png),
                "light": str(light_png),
                "r25": str(r25_png),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        reap_proc(xvfb)
        dnum = display.lstrip(":")
        Path(f"/tmp/.X{dnum}-lock").unlink(missing_ok=True)
        Path(f"/tmp/.X11-unix/X{dnum}").unlink(missing_ok=True)


if __name__ == "__main__":
    main()
