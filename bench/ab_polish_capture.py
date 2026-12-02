#!/usr/bin/env python3
"""Stage C Visual Polish Verification & 200% HiDPI Side-by-Side Capture.

Runs strictly on a private hidden 4K Xvfb (:120..:199) + isolated dbus-daemon
with isolated HOME/XDG_CONFIG_HOME/XDG_RUNTIME_DIR, reading installed system/user
icon themes strictly READ-ONLY via NFUA_ICON_DIRS, and saves 4 verification PNGs
under bench/out/polish/:
  1. compare_taskbar_polished.png      (Real PNG/SVG icons + DD.MM.YYYY + 90-deg 3x3 logo)
  2. compare_startmenu_polished.png    (Classic 2-Column with real PNG/SVG icons)
  3. startmenu_modern_polished.png     (Modern Centered Grid + real icons + vector footer)
  4. compare_actioncenter_polished.png (Python vs Rust: Keep awake + Volume + 12 vector tiles)
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

LAB_ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = LAB_ROOT / "bench" / "out" / "polish"
RELEASE = LAB_ROOT / "target" / "release"
REAL_USER_ICONS = Path.home() / ".local" / "share" / "icons"
PILOT6A_AC_SHOT = LAB_ROOT / "bench" / "out" / "pilot6a" / "compare_actioncenter.png"


def pick_free_display(lo: int = 120, hi: int = 199) -> str:
    for d in range(lo, hi + 1):
        if not Path(f"/tmp/.X{d}-lock").exists() and not Path(f"/tmp/.X11-unix/X{d}").exists():
            return f":{d}"
    raise RuntimeError("No free Xvfb display in :120..:199")


def reap(proc: subprocess.Popen | None) -> None:
    if proc is None:
        return
    try:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=2.0)
    except Exception:
        pass


def ask_unix(sock: Path, msg: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(str(sock))
        s.sendall((msg.rstrip("\n") + "\n").encode())
        chunks = []
        while True:
            b = s.recv(65536)
            if not b:
                break
            chunks.append(b)
            if b"\n" in b:
                break
        return b"".join(chunks).decode("utf-8", errors="replace").strip()
    finally:
        s.close()


def capture_crop(display: str, rect: list[int]) -> Image.Image:
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display}
    xwd_bytes = subprocess.check_output(["xwd", "-root", "-silent"], env=env)
    hdr_size, _ver, _fmt, _depth, w, h = struct.unpack(">6I", xwd_bytes[:24])
    bpl = struct.unpack(">I", xwd_bytes[48:52])[0]
    ncolors = struct.unpack(">I", xwd_bytes[76:80])[0]
    off = hdr_size + ncolors * 12
    img = Image.frombuffer("RGB", (w, h), xwd_bytes[off:], "raw", "BGRX", bpl, 1).copy()
    x, y, rw, rh = rect
    return img.crop((max(0, x), max(0, y), min(w, x + rw), min(h, y + rh))).copy()


def read_rss_pss_mb(pid: int) -> tuple[float, float]:
    rss = pss = 0.0
    try:
        for ln in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if ln.startswith("Rss:"):
                rss = int(ln.split()[1]) / 1024.0
            elif ln.startswith("Pss:"):
                pss = int(ln.split()[1]) / 1024.0
    except Exception:
        pass
    return round(rss, 2), round(pss, 2)


def load_font(sz: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    for cand in (
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ):
        if Path(cand).is_file():
            return ImageFont.truetype(cand, sz)
    return ImageFont.load_default()


def wait_sock(sock: Path, deadline: float = 6.0) -> None:
    t0 = time.monotonic()
    while True:
        if sock.exists():
            try:
                if ask_unix(sock, "PING") == "PONG":
                    return
            except Exception:
                pass
        if time.monotonic() - t0 > deadline:
            raise RuntimeError(f"Timeout waiting for socket {sock}")
        time.sleep(0.02)


def main() -> int:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp_root = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-polish-"))
    disp = pick_free_display()
    xvfb = None
    procs: list[subprocess.Popen] = []
    dbus_proc = None

    try:
        print(f"[1/5] Starting private 4K Xvfb {disp} (3840x2160x24 @ 192 DPI) ...")
        xvfb = subprocess.Popen(
            [
                "prlimit", "--core=1:1",
                "Xvfb", disp,
                "-screen", "0", "3840x2160x24",
                "-dpi", "192",
                "-nolisten", "tcp",
                "+extension", "Composite",
                "+extension", "RENDER",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        t0 = time.monotonic()
        while not Path(f"/tmp/.X11-unix/X{disp[1:]}").exists():
            if time.monotonic() - t0 > 5.0:
                raise RuntimeError("Xvfb failed to start")
            time.sleep(0.02)

        home = tmp_root / "home"
        rt = tmp_root / "runtime"
        for sub in (
            home / ".config" / "nfua" / "shell",
            home / ".config" / "nfua" / "taskbar",
            home / ".config" / "nfua" / "startmenu",
            home / ".config" / "nfua" / "actioncenter",
            home / ".local" / "share" / "applications",
            rt,
        ):
            sub.mkdir(parents=True, exist_ok=True)
        os.chmod(rt, 0o700)

        (home / ".config" / "nfua" / "shell" / "theme.json").write_text(
            json.dumps({"shell": "dark", "apps": "dark", "accent": "#0078d7"})
        )
        (home / ".config" / "nfua" / "shell" / "fonts.json").write_text(
            json.dumps({"smoothing": "on"})
        )

        # Realistic .desktop apps so Start Menu + Taskbar resolve real NFUA/system PNG & SVG icons!
        demo_apps = [
            ("nfua-explorer", "File Explorer", "nfua-explorer", "nfua-explorer"),
            ("nfua-settings", "Settings", "nfua-settings", "nfua-settings-control"),
            ("nfua-games", "Game Library", "nfua-games", "nfua-games"),
            ("nfua-calc", "Calculator", "nfua-calc", "nfua-calc"),
            ("nfua-notepad", "Notepad", "nfua-notepad", "nfua-notepad"),
            ("nfua-install", "App Installer", "nfua-install", "nfua-install"),
            ("nfua-paint", "Paint", "nfua-paint", "nfua-paint"),
            ("nfua-taskmgr", "Task Manager", "nfua-taskmgr", "nfua-taskmgr"),
            ("nfua-photoviewer", "Photo Viewer", "nfua-photoviewer", "nfua-photoviewer"),
            ("xfce4-terminal", "Terminal", "xfce4-terminal", "utilities-terminal"),
            ("web-browser", "Web Browser", "firefox", "web-browser"),
        ]
        for app_id, name, exec_cmd, ico in demo_apps:
            (home / ".local" / "share" / "applications" / f"{app_id}.desktop").write_text(
                f"[Desktop Entry]\nType=Application\nName={name}\nExec={exec_cmd}\nIcon={ico}\n"
            )

        # Start private session D-Bus for Action Center
        dbus_sock = rt / "bus"
        dbus_proc = subprocess.Popen(
            [
                "prlimit", "--core=1:1",
                "dbus-daemon", "--session",
                f"--address=unix:path={dbus_sock}",
                "--nofork", "--nopidfile",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        t0 = time.monotonic()
        while not dbus_sock.exists():
            if time.monotonic() - t0 > 4.0:
                raise RuntimeError("dbus-daemon failed")
            time.sleep(0.02)

        icon_dirs = []
        if REAL_USER_ICONS.is_dir():
            icon_dirs.append(str(REAL_USER_ICONS))
        icon_dirs.extend(["/usr/share/icons", "/usr/share/pixmaps"])

        base_env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": disp,
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local" / "share"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "XDG_RUNTIME_DIR": str(rt),
            "XDG_DATA_DIRS": "/usr/local/share:/usr/share",
            "NFUA_ICON_DIRS": ":".join(icon_dirs),
            "DBUS_SESSION_BUS_ADDRESS": f"unix:path={dbus_sock}",
            "QT_SCREEN_SCALE_FACTORS": "2",
            "QT_NO_XDG_DESKTOP_PORTAL": "1",
        }

        metrics: dict[str, object] = {}
        f_title = load_font(22)

        # --- 1. Taskbar Polished Capture ---
        print("[2/5] Capturing polished nfua-taskbar-rs (real PNG/SVG icons + DD.MM.YYYY + 90-deg logo) ...")
        (home / ".config" / "nfua" / "taskbar" / "config.json").write_text(
            json.dumps({
                "style": "classic",
                "alignment": "left",
                "size": "normal",
                "edge": "bottom",
                "search": {"mode": "box", "box_width": 300, "box_text": "Type here to search"},
                "pinned": ["nfua-explorer", "web-browser", "nfua-games", "nfua-settings", "nfua-taskmgr"],
                "clock": {"date": "%d.%m.%Y"},
            })
        )
        tb_sock = rt / "taskbar.sock"
        tb_geom = rt / "taskbar-geom.json"
        tb_env = dict(
            base_env,
            NFUA_TASKBAR_SOCKET=str(tb_sock),
            NFUA_TASKBAR_GEOMETRY_FILE=str(tb_geom),
            NFUA_TASKBAR_DRYRUN="1",
        )
        tb = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RELEASE / "nfua-taskbar-rs"), "--daemon"],
            env=tb_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(tb)
        wait_sock(tb_sock)
        t0 = time.monotonic()
        while not tb_geom.exists() and time.monotonic() - t0 < 3.0:
            time.sleep(0.02)
        time.sleep(0.15)
        g_tb = json.loads(tb_geom.read_text())
        r13_gap = g_tb["parts"]["search"][0] - (g_tb["parts"]["start"][0] + g_tb["parts"]["start"][2])
        assert r13_gap == 0, f"R13 gap must be 0px, got {r13_gap}"
        tb_img = capture_crop(disp, g_tb["rect"])
        tb_rss, tb_pss = read_rss_pss_mb(tb.pid)
        metrics["taskbar"] = {"rss_mb": tb_rss, "pss_mb": tb_pss, "r13_gap_px": r13_gap}
        ask_unix(tb_sock, "QUIT")
        reap(tb)

        tb_half = tb_img.resize((tb_img.width // 2, tb_img.height // 2), Image.Resampling.LANCZOS)
        left_crop = tb_img.crop((0, 0, min(1920, tb_img.width), tb_img.height))
        right_crop = tb_img.crop((max(0, tb_img.width - 760), 0, tb_img.width, tb_img.height))
        cw = max(tb_half.width, left_crop.width) + 40
        ch = 56 + tb_half.height + 56 + left_crop.height + 56 + right_crop.height + 40
        canvas = Image.new("RGB", (cw, ch), (18, 20, 24))
        dr = ImageDraw.Draw(canvas)
        y = 14
        dr.text((20, y), f"Rust nfua-taskbar-rs Polished — Full 4K Width (0.5x) | RSS {tb_rss} MB / PSS {tb_pss} MB | R13 gap={r13_gap}px", fill=(103, 232, 249), font=f_title)
        y += 38
        canvas.paste(tb_half, (20, y))
        y += tb_half.height + 22
        dr.text((20, y), "Left Cluster @ 1:1 200% HiDPI (Strict 90-deg 3x3 Logo + 0px R13 Gap + Real NFUA Icons)", fill=(230, 234, 240), font=f_title)
        y += 38
        canvas.paste(left_crop, (20, y))
        y += left_crop.height + 22
        dr.text((20, y), "Right Cluster @ 1:1 200% HiDPI (Locale DD.MM.YYYY Date Format)", fill=(230, 234, 240), font=f_title)
        y += 38
        canvas.paste(right_crop, (20, y))
        canvas.save(OUT_DIR / "compare_taskbar_polished.png")

        # --- 2. Start Menu Classic & Modern Polished Captures ---
        print("[3/5] Capturing polished nfua-startmenu-rs (Classic + Modern Grid with real icons & vector footer) ...")
        (home / ".config" / "nfua" / "startmenu" / "config.json").write_text(
            json.dumps({
                "layout": "classic",
                "size": "normal",
                "show_recent": True,
                "pinned": [
                    "nfua-explorer.desktop",
                    "nfua-settings.desktop",
                    "nfua-games.desktop",
                    "nfua-calc.desktop",
                    "nfua-notepad.desktop",
                ],
            })
        )
        sm_sock = rt / "startmenu.sock"
        sm_env = dict(
            base_env,
            NFUA_STARTMENU_SERVER=str(sm_sock),
            NFUA_STARTMENU_DRYRUN="1",
            NFUA_STARTMENU_ONLY_USER_APPS="1",
        )
        sm = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RELEASE / "nfua-startmenu-rs"), "--daemon"],
            env=sm_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(sm)
        wait_sock(sm_sock)
        ask_unix(sm_sock, "SHOW")
        time.sleep(0.15)
        st_cl = json.loads(subprocess.check_output([str(RELEASE / "nfua-startmenu-rs"), "--status"], env=sm_env).decode())
        sm_cl_img = capture_crop(disp, st_cl["rect"])

        # Switch live to Modern Centered Grid
        subprocess.run([str(RELEASE / "nfua-startmenu-rs"), "--set", "layout", "modern"], env=sm_env, check=True, stdout=subprocess.DEVNULL)
        time.sleep(0.15)
        st_mod = json.loads(subprocess.check_output([str(RELEASE / "nfua-startmenu-rs"), "--status"], env=sm_env).decode())
        sm_mod_img = capture_crop(disp, st_mod["rect"])

        ask_unix(sm_sock, "HIDE")
        time.sleep(0.15)
        sm_rss, sm_pss = read_rss_pss_mb(sm.pid)
        metrics["startmenu"] = {"rss_mb": sm_rss, "pss_mb": sm_pss}
        ask_unix(sm_sock, "q")
        reap(sm)

        cw = sm_cl_img.width + 48
        ch = sm_cl_img.height + 74
        sc_canvas = Image.new("RGB", (cw, ch), (18, 20, 24))
        dr = ImageDraw.Draw(sc_canvas)
        dr.text((24, 18), f"Rust Start Menu Classic Polished (RSS {sm_rss} MB / PSS {sm_pss} MB)", fill=(103, 232, 249), font=load_font(18))
        sc_canvas.paste(sm_cl_img, (24, 54))
        sc_canvas.save(OUT_DIR / "compare_startmenu_polished.png")

        cw = sm_mod_img.width + 48
        ch = sm_mod_img.height + 74
        sm_canvas = Image.new("RGB", (cw, ch), (18, 20, 24))
        dr = ImageDraw.Draw(sm_canvas)
        dr.text((24, 18), "Rust nfua-startmenu-rs Modern Grid Polished (Real Icons + Vector Folder / Gear / Power Footer)", fill=(103, 232, 249), font=f_title)
        sm_canvas.paste(sm_mod_img, (24, 54))
        sm_canvas.save(OUT_DIR / "startmenu_modern_polished.png")

        # --- 3. Action Center Polished Capture (Side-by-Side with Python reference!) ---
        print("[4/5] Capturing polished nfua-actioncenter-rs (Keep awake + Volume bar + 12 vector quick tiles) ...")
        ac_sock = rt / "actioncenter.sock"
        ac_env = dict(base_env, NFUA_AC_SERVER=str(ac_sock), NFUA_AC_TEST="1")
        ac = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RELEASE / "nfua-actioncenter-rs"), "--daemon"],
            env=ac_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(ac)
        wait_sock(ac_sock)
        time.sleep(0.15)

        notifs = [
            ("NFUA System", "Привіт Київ — Оновлення завершено", "Усі 18 сервісів працюють бездоганно є і ї ґ", 1),
            ("Cargo Build", "Release build succeeded", "nfua-taskbar-rs + nfua-startmenu-rs + nfua-actioncenter-rs", 1),
            ("Security", "Firewall status", "Private profile active on workstation", 2),
            ("Downloads", "Backup verified", "Nightly snapshot integrity check passed", 1),
            ("Calendar", "Standup in 10 minutes", "Stage C visual parity sign-off", 1),
        ]
        for app_nm, summ, body, urg in notifs:
            subprocess.run(
                [
                    "gdbus", "call", "--session",
                    "--dest", "org.freedesktop.Notifications",
                    "--object-path", "/org/freedesktop/Notifications",
                    "--method", "org.freedesktop.Notifications.Notify",
                    app_nm, "0", "", summ, body, "[]",
                    f"{{'urgency': <byte {urg}>}}", "5000",
                ],
                env=base_env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
        time.sleep(0.15)
        ask_unix(ac_sock, "SHOW")
        time.sleep(0.15)
        ac_shot = tmp_root / "actioncenter_polished.png"
        ask_unix(ac_sock, f"SHOT {ac_shot}")
        ask_unix(ac_sock, "HIDE")
        time.sleep(0.15)
        ac_rss, ac_pss = read_rss_pss_mb(ac.pid)
        metrics["actioncenter"] = {"rss_mb": ac_rss, "pss_mb": ac_pss}
        ask_unix(ac_sock, "QUIT")
        reap(ac)

        ac_img = Image.open(ac_shot).convert("RGB")
        ac_half = ac_img.resize((ac_img.width // 2, ac_img.height // 2), Image.Resampling.LANCZOS)
        if PILOT6A_AC_SHOT.is_file():
            prev = Image.open(PILOT6A_AC_SHOT).convert("RGB")
            py_half = prev.crop((0, 0, prev.width // 2, prev.height))
            cw = py_half.width + ac_half.width + 40
            ch = max(py_half.height, ac_half.height + 54)
            ac_canvas = Image.new("RGB", (cw, ch), (18, 20, 24))
            dr = ImageDraw.Draw(ac_canvas)
            ac_canvas.paste(py_half, (0, 0))
            dr.text((py_half.width + 20, 14), f"Rust Action Center Polished ({ac_rss} / {ac_pss} MB)", fill=(103, 232, 249), font=load_font(14))
            ac_canvas.paste(ac_half, (py_half.width + 20, 46))
            ac_canvas.save(OUT_DIR / "compare_actioncenter_polished.png")
        else:
            ac_half.save(OUT_DIR / "compare_actioncenter_polished.png")

        print("[5/5] Writing Stage C polish summary JSON ...")
        (OUT_DIR / "results.json").write_text(json.dumps({
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "display": disp,
            "metrics": metrics,
            "screenshots": [
                str(OUT_DIR / "compare_taskbar_polished.png"),
                str(OUT_DIR / "compare_startmenu_polished.png"),
                str(OUT_DIR / "startmenu_modern_polished.png"),
                str(OUT_DIR / "compare_actioncenter_polished.png"),
            ],
        }, indent=2))
        print(f"STAGE C POLISH CAPTURED OK: taskbar={tb_rss}/{tb_pss}MB, startmenu={sm_rss}/{sm_pss}MB, actioncenter={ac_rss}/{ac_pss}MB")
        return 0
    finally:
        for p in procs:
            reap(p)
        reap(dbus_proc)
        reap(xvfb)
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
