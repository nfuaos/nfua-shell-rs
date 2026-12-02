#!/usr/bin/env python3
"""Polish & Stress Verification Suite for `nfua-calc-rs`:
- CLI theme hooks (--keys, --get theme, --set theme=light|dark|auto, --status)
- Live X11 XTest 1-click Sun/Moon White <-> Dark toggle + persistence across close/reopen
- Live X11 XTest Nav Drawer Theme row (Auto / Light / Dark pills)
- Rapid 60-click button burst + rapid 5-mode switch + resize storm (including 1x1 edge)
- Exact p50 / p95 / p99 frame paint + SHM present latency & VmRSS/PSS measurements
- 200% HiDPI visual proof PNG: bench/out/calc_polish/shot_calc_white_toggle.png

Strictly isolated on private Xvfb display :215..:219 with prlimit --core=1:1.
Never touches :0 or live user configs.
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
RUST_BIN = ROOT / "target/release/nfua-calc-rs"
OUT_DIR = ROOT / "bench/out/calc_polish"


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
    for d in range(215, 220):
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
    raise RuntimeError("No free Xvfb display in :215..:219")


def make_env(
    display: str,
    tmp: Path,
    shell_theme: str = "dark",
    calc_settings: dict | None = None,
) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/calc").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": shell_theme, "apps": shell_theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    if calc_settings is not None:
        (cfg / "nfua/calc/settings.json").write_text(json.dumps(calc_settings))
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "NFUA_CALC_SCALE": "2",
    }


def ask_sock(sock_path: Path, cmd: str) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(3.0)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(65536)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def wait_sock(sock_path: Path, timeout: float = 5.0) -> None:
    dl = time.monotonic() + timeout
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING") == "PONG":
                    return
            except OSError:
                pass
        time.sleep(0.02)
    raise RuntimeError(f"Timeout waiting for socket {sock_path}")


def reap(proc: subprocess.Popen | None, expected_display: str | None = None) -> None:
    if proc is None:
        return
    if proc.poll() is None:
        if expected_display is not None:
            try:
                env_raw = Path(f"/proc/{proc.pid}/environ").read_bytes()
                if f"DISPLAY={expected_display}".encode() not in env_raw and b"Xvfb" not in Path(f"/proc/{proc.pid}/cmdline").read_bytes():
                    return
            except OSError:
                pass
        try:
            proc.terminate()
            proc.wait(timeout=2.0)
        except Exception:
            try:
                proc.kill()
                proc.wait(timeout=1.0)
            except Exception:
                pass


class XTestDriver:
    def __init__(self, display: str) -> None:
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.xtst = ctypes.CDLL("libXtst.so.6")
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XResizeWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_uint, ctypes.c_uint]
        self.x11.XSetInputFocus.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
        self.x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
        self.x11.XStringToKeysym.restype = ctypes.c_ulong
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XKeysymToKeycode.restype = ctypes.c_uint
        self.xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
        self.xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.dpy = self.x11.XOpenDisplay(display.encode())
        assert self.dpy, f"XOpenDisplay({display}) failed"

    def close(self) -> None:
        if self.dpy:
            self.x11.XCloseDisplay(self.dpy)
            self.dpy = None

    def move(self, x: int, y: int, delay: float = 0.015) -> None:
        self.xtst.XTestFakeMotionEvent(self.dpy, -1, int(x), int(y), 0)
        self.x11.XSync(self.dpy, 0)
        if delay > 0:
            time.sleep(delay)

    def click(self, x: int, y: int, delay: float = 0.012) -> None:
        self.xtst.XTestFakeMotionEvent(self.dpy, -1, int(x), int(y), 0)
        self.x11.XSync(self.dpy, 0)
        self.xtst.XTestFakeButtonEvent(self.dpy, 1, 1, 0)
        self.x11.XSync(self.dpy, 0)
        self.xtst.XTestFakeButtonEvent(self.dpy, 1, 0, 0)
        self.x11.XSync(self.dpy, 0)
        if delay > 0:
            time.sleep(delay)

    def focus(self, win_id: int) -> None:
        self.x11.XSetInputFocus(self.dpy, int(win_id), 1, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.02)

    def key(self, sym_name: str) -> None:
        ks = self.x11.XStringToKeysym(sym_name.encode())
        kc = self.x11.XKeysymToKeycode(self.dpy, ks)
        assert kc, f"No keycode for {sym_name}"
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 1, 0)
        self.x11.XSync(self.dpy, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 0, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.02)

    def resize_window(self, win_id: int, w: int, h: int) -> None:
        self.x11.XResizeWindow(self.dpy, int(win_id), max(1, int(w)), max(1, int(h)))
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.02)


def spawn_calc(env: dict[str, str], sock: Path, extra_args: list[str] | None = None) -> subprocess.Popen:
    cmd = ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--test-sock", str(sock)]
    if extra_args:
        cmd.extend(extra_args)
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    wait_sock(sock, timeout=5.0)
    return p


def compose_grid(panels: list[tuple[str, Path]], out_path: Path) -> None:
    ims = [(lbl, Image.open(p).convert("RGB")) for lbl, p in panels]
    col_w = max(im.width for _, im in ims)
    row_h = max(im.height for _, im in ims)
    pad = 36
    hdr = 48
    cols = 2
    rows = (len(ims) + 1) // 2
    total_w = cols * col_w + (cols + 1) * pad
    total_h = rows * (row_h + hdr) + (rows + 1) * pad
    canvas = Image.new("RGB", (total_w, total_h), (24, 28, 34))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 19)
    except OSError:
        font = ImageFont.load_default()
    for idx, (lbl, im) in enumerate(ims):
        r = idx // cols
        c = idx % cols
        x0 = pad + c * (col_w + pad)
        y0 = pad + r * (row_h + hdr + pad)
        draw.text((x0, y0 + 10), lbl, fill=(235, 240, 248), font=font)
        # Subtle 2px border frame around each panel
        fx = x0 + (col_w - im.width) // 2
        fy = y0 + hdr
        draw.rectangle([fx - 2, fy - 2, fx + im.width + 1, fy + im.height + 1], outline=(90, 100, 118), width=2)
        canvas.paste(im, (fx, fy))
    out_path.parent.mkdir(parents=True, exist_ok=True)
    canvas.save(out_path)


def main() -> None:
    assert RUST_BIN.exists(), f"Missing release binary: {RUST_BIN}"
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    display, xvfb = start_xvfb()
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-calc-polish-"))
    proc: subprocess.Popen | None = None
    xt: XTestDriver | None = None
    report: dict = {"display": display}

    try:
        # ------------------------------------------------------------------
        # 1. Verify CLI hooks (--keys, --get theme, --set theme, --status)
        # ------------------------------------------------------------------
        env = make_env(display, tmp, shell_theme="dark", calc_settings={"mode": "standard", "geometry": [120, 120, 680, 1120]})
        r_keys = subprocess.run([str(RUST_BIN), "--keys", "--json"], env=env, capture_output=True, text=True, check=True)
        assert "theme" in r_keys.stdout, f"theme missing from --keys: {r_keys.stdout}"

        r_get = subprocess.run([str(RUST_BIN), "--standalone", "--get", "theme"], env=env, capture_output=True, text=True, check=True)
        assert json.loads(r_get.stdout) == "auto"

        r_set_l = subprocess.run([str(RUST_BIN), "--standalone", "--set", "theme=light"], env=env, capture_output=True, text=True, check=True)
        assert json.loads(r_set_l.stdout) == "light"
        r_get2 = subprocess.run([str(RUST_BIN), "--standalone", "--get", "theme"], env=env, capture_output=True, text=True, check=True)
        assert json.loads(r_get2.stdout) == "light"

        r_bad = subprocess.run([str(RUST_BIN), "--standalone", "--set", "theme=neon"], env=env, capture_output=True, text=True)
        assert r_bad.returncode != 0

        # Reset back to auto for live GUI launch
        subprocess.run([str(RUST_BIN), "--standalone", "--set", "theme=auto"], env=env, check=True, stdout=subprocess.DEVNULL)
        report["cli_hooks"] = "PASS"

        # ------------------------------------------------------------------
        # 2. Launch Calculator (Dark shell + theme=auto -> starts Dark)
        # ------------------------------------------------------------------
        sock = tmp / "calc.sock"
        t_start = time.monotonic()
        proc = spawn_calc(env, sock)
        cold_start_ms = round((time.monotonic() - t_start) * 1000.0, 2)
        report["cold_start_ms"] = cold_start_ms

        xt = XTestDriver(display)
        st = json.loads(ask_sock(sock, "STATE"))
        assert st["dark"] is True and st["theme_pref"] == "auto", f"Unexpected initial state: {st}"
        gx, gy = st["geometry"][0], st["geometry"][1]
        assert "theme_toggle" in st["buttons"], f"theme_toggle button missing from header: {st['buttons'].keys()}"
        tx, ty = st["buttons"]["theme_toggle"]

        # Capture Dark baseline with Sun toggle icon hovered
        xt.move(gx + tx, gy + ty, delay=0.04)
        ask_sock(sock, f"SHOT {OUT_DIR / 'p0_dark_sun.png'}")

        # ------------------------------------------------------------------
        # 3. Live XTest rapid 1-click White <-> Dark toggle (20 flips!)
        # ------------------------------------------------------------------
        ask_sock(sock, "PERF_RESET")
        prev_dark = True
        for i in range(21):  # odd count -> ends in White (Light) theme!
            xt.click(gx + tx, gy + ty, delay=0.025)
            st = json.loads(ask_sock(sock, "STATE"))
            assert st["dark"] == (not prev_dark), f"Toggle flip {i} failed: {st}"
            expected_pref = "dark" if st["dark"] else "light"
            assert st["theme_pref"] == expected_pref, f"Expected {expected_pref}, got {st['theme_pref']}"
            prev_dark = st["dark"]
        assert st["dark"] is False and st["theme_pref"] == "light"
        toggle_perf = json.loads(ask_sock(sock, "PERF"))
        report["toggle_21_flips"] = {"pass": True, "perf": toggle_perf}

        # Verify persisted immediately to settings.json
        cfg_json = json.loads((Path(env["XDG_CONFIG_HOME"]) / "nfua/calc/settings.json").read_text())
        assert cfg_json.get("theme") == "light", f"theme not saved: {cfg_json}"

        # Close Calculator cleanly and REOPEN -> must remember White (Light) theme even though shell is Dark!
        ask_sock(sock, "QUIT")
        proc.wait(timeout=3.0)
        proc = None

        sock2 = tmp / "calc2.sock"
        proc = spawn_calc(env, sock2)
        st2 = json.loads(ask_sock(sock2, "STATE"))
        assert st2["dark"] is False and st2["theme_pref"] == "light", f"Reopen did not remember White theme: {st2}"
        report["reopen_persistence"] = "PASS (White theme remembered over Dark shell)"
        gx, gy = st2["geometry"][0], st2["geometry"][1]

        # ------------------------------------------------------------------
        # 4. Capture 200% HiDPI White (Light) proof shots (with real XTest clicks!)
        # ------------------------------------------------------------------
        # Type 0.1 + 0.2 = 0.3 via real clicks on White Standard
        for kid in ["0", "point", "1", "add", "0", "point", "2", "eq"]:
            bx, by = st2["buttons"][kid]
            xt.click(gx + bx, gy + by, delay=0.02)
        st2 = json.loads(ask_sock(sock2, "STATE"))
        assert st2["display"] == "0.3", f"Expected 0.3, got {st2['display']}"
        # Hover Moon toggle button to show crisp tooltip ("Switch to Dark theme")
        tx, ty = st2["buttons"]["theme_toggle"]
        xt.move(gx + tx, gy + ty, delay=0.05)
        p1 = OUT_DIR / "p1_white_standard_toggle.png"
        ask_sock(sock2, f"SHOT {p1}")

        # Open Nav drawer via real click on hamburger menu -> test Auto / Dark / Light pills!
        mx, my = st2["buttons"]["menu"]
        xt.click(gx + mx, gy + my, delay=0.04)
        st_nav = json.loads(ask_sock(sock2, "STATE"))
        assert st_nav["nav_open"] is True
        assert all(k in st_nav["buttons"] for k in ("theme_auto", "theme_light", "theme_dark")), f"Nav theme pills missing: {st_nav['buttons']}"

        # Click Dark pill -> Dark, Click Auto pill -> Auto (Dark shell), Click Light pill -> Light
        for pill, exp_pref, exp_dark in [
            ("theme_dark", "dark", True),
            ("theme_auto", "auto", True),
            ("theme_light", "light", False),
        ]:
            px_b, py_b = st_nav["buttons"][pill]
            xt.click(gx + px_b, gy + py_b, delay=0.03)
            chk = json.loads(ask_sock(sock2, "STATE"))
            assert chk["theme_pref"] == exp_pref and chk["dark"] is exp_dark, f"Nav pill {pill} mismatch: {chk}"
        report["nav_theme_pills"] = "PASS (Auto / Light / Dark)"

        # Move mouse off pills cleanly & shoot White Nav Drawer showing Theme pills!
        xt.move(gx + 10, gy + 10, delay=0.03)
        p2 = OUT_DIR / "p2_white_nav_theme.png"
        ask_sock(sock2, f"SHOT {p2}")

        # Close Nav drawer
        nmx, nmy = st_nav["buttons"]["nav_menu"]
        xt.click(gx + nmx, gy + nmy, delay=0.03)

        # Scientific White mode proof shot
        ask_sock(sock2, "MODE scientific")
        ask_sock(sock2, "RESIZE 680 1240")
        for k in ["3", "0", "sin"]:
            ask_sock(sock2, f"KEY {k}")
        p3 = OUT_DIR / "p3_white_scientific.png"
        ask_sock(sock2, f"SHOT {p3}")

        # Programmer White mode + F1 About modal proof shot
        ask_sock(sock2, "MODE programmer")
        ask_sock(sock2, "RESIZE 680 1240")
        for k in ["b:HEX", "D", "E", "A", "D", "B", "E", "E", "F"]:
            ask_sock(sock2, f"KEY {k}")
        p4_prog = OUT_DIR / "p4_white_programmer.png"
        ask_sock(sock2, f"SHOT {p4_prog}")

        # F1 About modal in White mode
        win_id = json.loads(ask_sock(sock2, "STATE"))["win_id"]
        xt.focus(win_id)
        xt.key("F1")
        time.sleep(0.05)
        p5_about = OUT_DIR / "p5_white_about.png"
        ask_sock(sock2, f"SHOT {p5_about}")
        xt.key("Escape")
        time.sleep(0.04)

        # Back to Standard for 60-click burst + mode switch + resize storm!
        ask_sock(sock2, "MODE standard")
        ask_sock(sock2, "RESIZE 680 1120")
        ask_sock(sock2, "KEY clr")
        time.sleep(0.05)
        st_std = json.loads(ask_sock(sock2, "STATE"))
        gx, gy = st_std["geometry"][0], st_std["geometry"][1]
        btns = st_std["buttons"]

        # ------------------------------------------------------------------
        # 5. Live X11 XTest Stress: 60-click burst + rapid mode switches + resize storm
        # ------------------------------------------------------------------
        ask_sock(sock2, "PERF_RESET")
        t_burst0 = time.monotonic()
        # 15 cycles x 4 clicks = 60 clicks: "1 + 1 =" repeated -> 15 * ... wait:
        # Clean sequence: 10 cycles of (1, 2, add, 3, 4, eq) = 60 real X11 clicks!
        seq = ["1", "2", "add", "3", "4", "eq"] * 10
        assert len(seq) == 60
        for kid in seq:
            bx, by = btns[kid]
            xt.click(gx + bx, gy + by, delay=0.004)
        burst_ms = round((time.monotonic() - t_burst0) * 1000.0, 2)
        time.sleep(0.05)
        st_after_burst = json.loads(ask_sock(sock2, "STATE"))
        assert st_after_burst["display"] == "46", f"Expected 46 after 60-click burst, got {st_after_burst['display']}"

        # Rapid mode switches (20 switches across all 5 modes)
        for _ in range(4):
            for m in ["standard", "scientific", "programmer", "length", "currency"]:
                assert ask_sock(sock2, f"MODE {m}") == "OK"

        # Resize storm (including tiny 1x1 XResizeWindow & huge 1920x1200)
        for rw, rh in [
            (640, 1000), (1400, 1120), (800, 1240), (1920, 1200),
            (680, 1120), (200, 200), (1200, 900), (680, 1120),
        ]:
            assert ask_sock(sock2, f"RESIZE {rw} {rh}") == "OK"
        # Real X11 tiny 1x1 resize edge case + restore
        xt.resize_window(win_id, 1, 1)
        xt.resize_window(win_id, 680, 1120)
        assert ask_sock(sock2, "PING") == "PONG"

        stress_perf = json.loads(ask_sock(sock2, "PERF"))
        rss_mb, pss_mb = read_mem_mb(proc.pid)
        report["stress_60_clicks_ms"] = burst_ms
        report["stress_paint_perf"] = stress_perf
        report["mem_mb"] = {"rss": rss_mb, "pss": pss_mb}

        # Compose 2x2 HiDPI proof composite
        proof_path = OUT_DIR / "shot_calc_white_toggle.png"
        compose_grid(
            [
                ("1. White (Light) Standard — Moon Toggle + Hover Tooltip", p1),
                ("2. Nav Drawer — Theme Row (Auto / Light / Dark Pills)", p2),
                ("3. White (Light) Scientific — Crisp High Contrast", p3),
                ("4. White (Light) Programmer — 64-bit Hex / Bases", p4_prog),
            ],
            proof_path,
        )
        report["proof_png"] = str(proof_path)

        ask_sock(sock2, "QUIT")
        proc.wait(timeout=3.0)
        proc = None

        (OUT_DIR / "polish_report.json").write_text(json.dumps(report, indent=2))
        print(json.dumps(report, indent=2))
    finally:
        if xt is not None:
            xt.close()
        reap(proc, expected_display=display)
        reap(xvfb, expected_display=display)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
