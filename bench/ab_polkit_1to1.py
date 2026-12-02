#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + wake-to-paint benchmark:
Python/PyQt6 `nfua-polkit-agent` (left) vs Rust `nfua-polkit-agent-rs` (right)
at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :345..:349 and private session dbus-daemon
with `prlimit --core=1:1`. Never touches :0, host PolicyKit, or live user configs.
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
RUST_BIN = ROOT / "target/release/nfua-polkit-agent-rs"
PY_SRC = ROOT.parent / "nfua-polkit-agent"
PY_RUN = PY_SRC / "run.py"
OUT_DIR = ROOT / "bench/out/polkit_1to1"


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


def clean_stale_display(d: int) -> None:
    lock = Path(f"/tmp/.X{d}-lock")
    if lock.exists():
        try:
            pid = int(lock.read_text().strip())
            os.kill(pid, 0)
        except (ValueError, ProcessLookupError, PermissionError, OSError):
            try:
                lock.unlink(missing_ok=True)
                Path(f"/tmp/.X11-unix/X{d}").unlink(missing_ok=True)
            except OSError:
                pass


def start_xvfb() -> tuple[int, str, subprocess.Popen]:
    for d in range(345, 350):
        clean_stale_display(d)
        if Path(f"/tmp/.X{d}-lock").exists() or Path(f"/tmp/.X11-unix/X{d}").exists():
            continue
        p = subprocess.Popen(
            ["Xvfb", f":{d}", "-screen", "0", "3840x2160x24", "-dpi", "96", "-nolisten", "tcp", "-noreset"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 3.0
        while time.monotonic() < dl:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return d, f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        reap(p)
    raise RuntimeError("No free Xvfb display in :345..:349")


def start_private_dbus(rt: Path) -> tuple[str, subprocess.Popen]:
    bus_sock = rt / "bus"
    addr = f"unix:path={bus_sock}"
    p = subprocess.Popen(
        ["dbus-daemon", "--session", f"--address={addr}", "--nofork", "--nopidfile"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    dl = time.monotonic() + 3.0
    while time.monotonic() < dl:
        if bus_sock.exists():
            return addr, p
        if p.poll() is not None:
            break
        time.sleep(0.02)
    reap(p)
    raise RuntimeError("Failed to start private dbus-daemon")


def make_env(display: str, tmp: Path, theme: str, bus_addr: str | None = None) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/shell/font-roles.json").write_text(json.dumps({"ui": "Arial"}))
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
        "NFUA_POLKIT_TEST": "1",
        "NFUA_HARNESS": "bench",
        "NFUA_HIDDEN_DISPLAY": display,
    }
    if bus_addr:
        env["DBUS_SESSION_BUS_ADDRESS"] = bus_addr
        env["NFUA_POLKIT_BUS_ADDRESS"] = bus_addr
        env["NFUA_POLKIT_USE_SESSION_BUS"] = "1"
    return env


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


def wait_sock(sock_path: Path) -> None:
    dl = time.monotonic() + 5.0
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING") == "PONG":
                    return
            except OSError:
                pass
        time.sleep(0.01)
    raise TimeoutError(f"Socket never became ready: {sock_path}")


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
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 20)
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 15), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + l_im.width, 15), right_lbl, fill=(90, 210, 255), font=font)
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


def bench_python_daemon(display: str) -> dict:
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-py-polkit-"))
    dbus_p = None
    proc = None
    try:
        rt = tmp / "rt"
        rt.mkdir(parents=True, exist_ok=True)
        bus_addr, dbus_p = start_private_dbus(rt)
        env = make_env(display, tmp, "dark", bus_addr=bus_addr)
        sock = rt / f"nfua-polkit-agent-{os.getuid()}.sock"
        t0 = time.perf_counter()
        proc = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--daemon"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_sock(sock)
        cold_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        time.sleep(0.35)
        idle_rss, idle_pss, idle_hwm = read_mem_mb(proc.pid)
        try:
            ask_sock(sock, "QUIT")
            proc.wait(timeout=2.0)
        except Exception:
            reap(proc)
        return {
            "cold_start_ms": cold_ms,
            "idle_rss_mb": idle_rss,
            "idle_pss_mb": idle_pss,
            "peak_rss_mb": idle_hwm,
        }
    finally:
        reap(proc)
        reap(dbus_p)
        shutil.rmtree(tmp, ignore_errors=True)


def bench_rust_daemon(display: str) -> dict:
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-rs-polkit-"))
    dbus_p = None
    proc = None
    try:
        rt = tmp / "rt"
        rt.mkdir(parents=True, exist_ok=True)
        bus_addr, dbus_p = start_private_dbus(rt)
        env = make_env(display, tmp, "dark", bus_addr=bus_addr)
        sock = rt / "polkit.sock"
        env["NFUA_POLKIT_AGENT_SERVER"] = str(sock)

        t0 = time.perf_counter()
        proc = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon", "--standalone"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_sock(sock)
        cold_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        time.sleep(0.25)
        idle_rss, idle_pss, _ = read_mem_mb(proc.pid)

        # Measure wake-to-paint latency across 9 iterations (MOCK_PROMPT -> painted + HIDE)
        wake_ms: list[float] = []
        active_rss = idle_rss
        for _ in range(9):
            tw0 = time.perf_counter()
            rep = ask_sock(sock, "MOCK_PROMPT")
            assert rep == "OK", f"MOCK_PROMPT failed: {rep}"
            wake_ms.append((time.perf_counter() - tw0) * 1000.0)
            r, _, _ = read_mem_mb(proc.pid)
            active_rss = max(active_rss, r)
            assert ask_sock(sock, "HIDE") == "OK"
            time.sleep(0.03)

        time.sleep(0.15)
        post_hide_rss, post_hide_pss, peak_hwm = read_mem_mb(proc.pid)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st.get("shm_bytes") == 0, f"Expected 0 shm_bytes when hidden, got {st}"

        try:
            ask_sock(sock, "QUIT")
            proc.wait(timeout=2.0)
        except Exception:
            reap(proc)

        return {
            "cold_start_ms": cold_ms,
            "idle_rss_mb": idle_rss,
            "idle_pss_mb": idle_pss,
            "post_hide_rss_mb": post_hide_rss,
            "post_hide_pss_mb": post_hide_pss,
            "active_rss_mb": active_rss,
            "peak_rss_mb": peak_hwm,
            "wake_to_paint_p50_ms": pct(wake_ms, 0.50),
            "wake_to_paint_p95_ms": pct(wake_ms, 0.95),
            "binary_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
        }
    finally:
        reap(proc)
        reap(dbus_p)
        shutil.rmtree(tmp, ignore_errors=True)


def capture_python_preview(display: str, out_png: Path, theme: str, destructive: bool = False, expanded: bool = False) -> float:
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-py-shot-"))
    proc = None
    try:
        env = make_env(display, tmp, theme)
        t0 = time.perf_counter()
        if expanded:
            script = f"""
import os, pwd, sys
sys.path.insert(0, {str(PY_SRC)!r})
from nfua_polkit_agent import wire
from PyQt6.QtCore import QTimer
from PyQt6.QtWidgets import QApplication
from nfua_common.qt import mode as qmode, widgets
from nfua_polkit_agent import agent
from nfua_polkit_agent.ui import dialog, look

with widgets.plain_platform_theme(drop_gl=True):
    qa = QApplication(["nfua-polkit-agent"])
lk = look.Look()
qa.setFont(lk.font())
def restyle(c, m):
    look.use(m, c)
    qa.setStyleSheet(lk.qss())
mf = qmode.follow(qa, restyle, which="apps", colours=look.table, pin={theme!r})
pw = pwd.getpwuid(os.getuid())
req = agent.AuthRequest(
    action_id="io.github.nfuaos.settings.apply",
    message="Authentication is required to apply system configuration changes",
    icon_name="preferences-system",
    details={{"program": "/usr/bin/nfua-settings", "unit": "system-tuning"}},
    cookie="demo-expanded",
    identities=[("unix-user", {{"uid": pw.pw_uid}}), ("unix-user", {{"uid": 0}})],
    invocation=None,
)
dlg = dialog.PolkitAuthDialog(lk, req, demo=True)
dlg.show_raised()
def tweak():
    dlg.details_btn.setChecked(True)
    dlg.caps_warn.setVisible(True)
    dlg.error_banner.setText("Incorrect password. Please try again.")
    dlg.error_banner.setVisible(True)
    dlg.adjustSize()
    QTimer.singleShot(250, grab)
def grab():
    scr = qa.primaryScreen()
    pm = scr.grabWindow(0)
    pm.save({str(out_png)!r})
    qa.quit()
QTimer.singleShot(200, tweak)
qa.exec()
mf.stop()
"""
            subprocess.run(["prlimit", "--core=1:1", "python3", "-c", script], env=env, check=True)
            im = Image.open(out_png).convert("RGB")
            bbox = im.getbbox()
            if bbox:
                im = im.crop(bbox)
            im.save(out_png)
            return round((time.perf_counter() - t0) * 1000.0, 2)
        else:
            cmd = ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--preview", f"--{theme}"]
            if destructive:
                cmd.append("--destructive")
            proc = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            time.sleep(0.85)
            grab_root_crop(display, out_png)
            return round((time.perf_counter() - t0) * 1000.0, 2)
    finally:
        reap(proc)
        shutil.rmtree(tmp, ignore_errors=True)


def capture_rust_preview(display: str, out_png: Path, theme: str, extra: list[str]) -> float:
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-rs-shot-"))
    try:
        env = make_env(display, tmp, theme)
        t0 = time.perf_counter()
        cmd = ["prlimit", "--core=1:1", str(RUST_BIN), "--preview", f"--{theme}", "--shot", str(out_png)] + extra
        subprocess.run(cmd, env=env, check=True)
        return round((time.perf_counter() - t0) * 1000.0, 2)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main() -> None:
    if not RUST_BIN.is_file():
        raise SystemExit(f"Missing release binary: {RUST_BIN} (run cargo build --release -p nfua-polkit-agent-rs)")
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    d_num, display, xvfb = start_xvfb()
    try:
        print(f"Benchmarking on isolated Xvfb {display} ...")
        py_res = bench_python_daemon(display)
        rs_res = bench_rust_daemon(display)

        # Capture 200% HiDPI side-by-side proofs
        shots = [
            ("dark", "dark", False, False, [], "compare_polkit_dark.png"),
            ("light", "light", False, False, [], "compare_polkit_light.png"),
            ("destructive", "dark", True, False, ["--destructive"], "compare_polkit_destructive.png"),
            (
                "expanded",
                "dark",
                False,
                True,
                ["--multi-user", "--expanded", "--caps", "--error", "Incorrect password. Please try again."],
                "compare_polkit_expanded.png",
            ),
        ]
        shot_meta = {}
        for tag, mode, destr, exp, rs_extra, out_name in shots:
            py_png = OUT_DIR / f"py_{tag}.png"
            rs_png = OUT_DIR / f"rs_{tag}.png"
            capture_python_preview(display, py_png, mode, destructive=destr, expanded=exp)
            capture_rust_preview(display, rs_png, mode, rs_extra)
            py_sz = Image.open(py_png).size
            rs_sz = Image.open(rs_png).size
            compose_side_by_side(
                py_png,
                rs_png,
                OUT_DIR / out_name,
                f"Python/PyQt6 ({py_res['idle_rss_mb']} MB idle) — {py_sz[0]}x{py_sz[1]}",
                f"Rust Native ({rs_res['idle_rss_mb']} MB idle, {rs_res['wake_to_paint_p50_ms']} ms) — {rs_sz[0]}x{rs_sz[1]}",
            )
            shot_meta[tag] = {"python_px": list(py_sz), "rust_px": list(rs_sz), "compare": str(OUT_DIR / out_name)}

        results = {
            "python": py_res,
            "rust": rs_res,
            "speedup_cold_start_x": round(py_res["cold_start_ms"] / max(rs_res["cold_start_ms"], 0.1), 2),
            "rss_reduction_x": round(py_res["idle_rss_mb"] / max(rs_res["idle_rss_mb"], 0.1), 2),
            "pss_reduction_x": round(py_res["idle_pss_mb"] / max(rs_res["idle_pss_mb"], 0.1), 2),
            "shots": shot_meta,
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        reap(xvfb)
        Path(f"/tmp/.X{d_num}-lock").unlink(missing_ok=True)
        Path(f"/tmp/.X11-unix/X{d_num}").unlink(missing_ok=True)


if __name__ == "__main__":
    main()
