#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency + live X11 xtest benchmark:
Python/PyQt6 `nfua-overlay` (left) vs Rust `nfua-overlay-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :275..:279 with prlimit --core=1:1.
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
RUST_BIN = ROOT / "target/release/nfua-overlay-rs"
PY_SRC = Path(os.environ.get("NFUA_OVERLAY_PY_DIR", str(ROOT.parent / "nfua-overlay")))
PY_RUN = PY_SRC / "run.py"
OUT_DIR = ROOT / "bench/out/overlay_1to1"

FAKE_GPU = {
    "name": "GeForce RTX 4070 Ti",
    "temp": 52,
    "load": 24,
    "power": 115,
    "power_limit": 240,
    "vram_used": 3800 * 1024 * 1024,
    "vram_total": 12288 * 1024 * 1024,
    "clock": 2745,
    "fan": 38,
}


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    rss_kb = hwm_kb = pss_kb = 0.0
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


def read_cpu_ticks(pid: int) -> int:
    try:
        stat = Path(f"/proc/{pid}/stat").read_text()
        rest = stat.rsplit(")", 1)[1].split()
        return int(rest[11]) + int(rest[12])
    except Exception:
        return 0


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(275, 280):
        if Path(f"/tmp/.X{d}-lock").exists() or Path(f"/tmp/.X11-unix/X{d}").exists():
            continue
        p = subprocess.Popen(
            ["prlimit", "--core=1:1", "Xvfb", f":{d}", "-screen", "0", "3840x2160x24", "-dpi", "96", "-noreset"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 4.0
        while time.monotonic() < dl:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.02)
        reap(p)
    raise RuntimeError("No free Xvfb display in :275..:279")


def reap(p: subprocess.Popen | None) -> None:
    if p is None:
        return
    if p.poll() is None:
        try:
            p.terminate()
            p.wait(timeout=2.0)
        except Exception:
            try:
                p.kill()
                p.wait(timeout=1.5)
            except Exception:
                pass


def make_env(display: str, tmp: Path, mode: str, readonly: bool = False, dry_run: bool = True) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/overlay").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    os.chmod(rt, 0o700)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": mode, "apps": mode, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    gpu_fake = tmp / "gpu.json"
    gpu_fake.write_text(json.dumps(FAKE_GPU))
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_OVERLAY_GPU_FAKE": str(gpu_fake),
        "NFUA_OVERLAY_PANEL_IDLE_MS": "600000",
    }
    if dry_run:
        env["NFUA_OVERLAY_DRYRUN"] = "1"
    if readonly:
        env["NFUA_OVERLAY_READONLY"] = "1"
    return env


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode())
    buf = b""
    while not buf.endswith(b"\n"):
        chunk = s.recv(65536)
        if not chunk:
            break
        buf += chunk
    s.close()
    return buf.decode("utf-8", "replace").strip()


def wait_sock(rt: Path, pattern: str = "*nfua-overlay-panel*", timeout: float = 6.0) -> Path:
    dl = time.monotonic() + timeout
    while time.monotonic() < dl:
        for p in rt.rglob(pattern):
            if p.is_socket():
                try:
                    r = ask_sock(p, "PING", timeout=1.0)
                    if r in ("PONG", "OK"):
                        return p
                except OSError:
                    pass
        time.sleep(0.02)
    raise TimeoutError(f"Socket matching {pattern} never became ready in {rt}")


def grab_crop(display: str, out_png: Path, rect: list[int] | None = None) -> None:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); scr = app.primaryScreen(); "
            "pm = scr.grabWindow(0); pm.save(sys.argv[1])",
            str(out_png),
        ],
        env={"PATH": os.environ["PATH"], "DISPLAY": display, "QT_QPA_PLATFORM": "xcb"},
        check=True,
    )
    im = Image.open(out_png).convert("RGB")
    if rect and len(rect) == 4 and rect[2] > 0 and rect[3] > 0:
        x, y, w, h = rect
        im = im.crop((max(0, x), max(0, y), min(im.width, x + w), min(im.height, y + h)))
    else:
        bb = im.getbbox()
        if bb:
            im = im.crop(bb)
    im.save(out_png)


class XTestDriver:
    """Direct libXtst wrapper strictly targeting our private Xvfb display."""

    def __init__(self, display: str) -> None:
        assert int(display.lstrip(":").split(".")[0]) >= 120, f"Refusing non-private display {display}"
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.xtst = ctypes.CDLL("libXtst.so.6")
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.x11.XFlush.argtypes = [ctypes.c_void_p]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XKeysymToKeycode.restype = ctypes.c_uint
        self.xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
        self.xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.dpy = self.x11.XOpenDisplay(display.encode())
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({display}) failed")

    def move(self, x: int, y: int) -> None:
        self.xtst.XTestFakeMotionEvent(self.dpy, -1, int(x), int(y), 0)
        self.x11.XSync(self.dpy, 0)

    def click(self, x: int, y: int, button: int = 1) -> None:
        self.move(x, y)
        self.xtst.XTestFakeButtonEvent(self.dpy, button, 1, 0)
        self.xtst.XTestFakeButtonEvent(self.dpy, button, 0, 0)
        self.x11.XSync(self.dpy, 0)

    def wheel_burst(self, x: int, y: int, button: int = 4, count: int = 3) -> None:
        self.move(x, y)
        for _ in range(count):
            self.xtst.XTestFakeButtonEvent(self.dpy, button, 1, 0)
            self.xtst.XTestFakeButtonEvent(self.dpy, button, 0, 0)
        self.x11.XSync(self.dpy, 0)

    def key(self, keysym: int) -> None:
        kc = self.x11.XKeysymToKeycode(self.dpy, keysym)
        assert kc != 0, f"keysym {hex(keysym)} has no keycode"
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 0, 0)
        self.x11.XSync(self.dpy, 0)

    def close(self) -> None:
        if self.dpy:
            self.x11.XCloseDisplay(self.dpy)
            self.dpy = None


def load_font(sz: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    for p in (
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ):
        if Path(p).is_file():
            return ImageFont.truetype(p, sz)
    return ImageFont.load_default()


def compose_rows(rows: list[tuple[str, Path, str, Path]], out_path: Path) -> None:
    pad = 24
    hdr = 44
    font = load_font(20)
    tmp_draw = ImageDraw.Draw(Image.new("RGB", (10, 10)))
    loaded = []
    col_l_w = 0
    col_r_w = 0
    total_h = pad
    for l_lbl, l_p, r_lbl, r_p in rows:
        li = Image.open(l_p).convert("RGB")
        ri = Image.open(r_p).convert("RGB")
        lw_txt = int(tmp_draw.textlength(l_lbl, font=font)) + 16
        rw_txt = int(tmp_draw.textlength(r_lbl, font=font)) + 16
        col_l_w = max(col_l_w, li.width, lw_txt)
        col_r_w = max(col_r_w, ri.width, rw_txt)
        total_h += max(li.height, ri.height) + hdr + pad
        loaded.append((l_lbl, li, r_lbl, ri))

    max_w = col_l_w + col_r_w + pad * 3
    canvas = Image.new("RGB", (max_w, total_h), (14, 17, 23))
    draw = ImageDraw.Draw(canvas)
    y = pad
    for l_lbl, li, r_lbl, ri in loaded:
        draw.text((pad, y + 8), l_lbl, fill=(235, 238, 245), font=font)
        rx = pad * 2 + col_l_w
        draw.text((rx, y + 8), r_lbl, fill=(80, 210, 255), font=font)
        canvas.paste(li, (pad, y + hdr))
        canvas.paste(ri, (rx, y + hdr))
        y += max(li.height, ri.height) + hdr + pad
    canvas.save(out_path)


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * p))))
    return round(s[idx], 2)


def capture_python_hud_box(display: str, env: dict[str, str], out_png: Path) -> None:
    """Render Python's real `HudPreview` at 200% HiDPI and crop the full HUD card for A/B comparison."""
    code = f"""
import sys
from PyQt6.QtWidgets import QApplication
sys.path.insert(0, {str(PY_SRC)!r})
from nfua_overlay import wire, settings, hud
from nfua_overlay.ui import look, hudpreview
app = QApplication([])
lk = look.Look(2.0)
w = hudpreview.HudPreview(lk, scale=1.0)
w.freeze(True)
w.setFixedSize(1120, 630)
s = settings.load()
s["hud_preset"] = "pro"
s["hud_opacity"] = 92
w.set_state(s, hud.caps(), "GeForce RTX 4070 Ti")
w.set_zoom(1.0)
pm = w.grab()
pm.save(sys.argv[1])
"""
    raw = out_png.with_suffix(".raw.png")
    subprocess.run(["prlimit", "--core=1:1", "python3", "-c", code, str(raw)], env=env, check=True)
    im = Image.open(raw).convert("RGB")
    crop = im.crop((0, 0, min(im.width, 500), min(im.height, 440)))
    crop.save(out_png)
    raw.unlink(missing_ok=True)


def main() -> int:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_RUN.exists():
        raise SystemExit(f"Python reference not found: {PY_RUN}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-overlay-"))
    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        # =====================================================================
        # 1. RUST LIVE X11 INTERACTIVE XTEST + MEMORY + LATENCY BENCHMARK
        # =====================================================================
        env_rs = make_env(disp, tmp / "rs_live", "dark", readonly=False, dry_run=True)
        p_rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon", "--dry-run"],
            env=env_rs,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        procs.append(p_rs)
        sock_rs = wait_sock(Path(env_rs["XDG_RUNTIME_DIR"]))
        time.sleep(0.2)

        rs_hid_rss, rs_hid_pss, _ = read_mem_mb(p_rs.pid)
        t_cpu0 = read_cpu_ticks(p_rs.pid)
        time.sleep(0.5)
        t_cpu1 = read_cpu_ticks(p_rs.pid)
        rs_idle_cpu_ticks = t_cpu1 - t_cpu0

        # First-open (lazy X11 init) + 10 warm Alt+Z toggle cycles
        t_first = time.perf_counter()
        assert ask_sock(sock_rs, "SHOW") == "OK"
        rs_first_open_ms = round((time.perf_counter() - t_first) * 1000.0, 2)
        assert ask_sock(sock_rs, "HIDE") == "OK"

        rs_toggle_ms: list[float] = []
        for _ in range(10):
            t0 = time.perf_counter()
            assert ask_sock(sock_rs, "SHOW") == "OK"
            rs_toggle_ms.append((time.perf_counter() - t0) * 1000.0)
            assert ask_sock(sock_rs, "HIDE") == "OK"

        # Active & post-hide memory
        ask_sock(sock_rs, "SHOW")
        time.sleep(0.15)
        rs_act_rss, rs_act_pss, rs_peak_rss = read_mem_mb(p_rs.pid)

        # Live X11 XTest interaction suite!
        xt = XTestDriver(disp)
        xtest_checks: dict[str, bool] = {}
        try:
            st0 = json.loads(ask_sock(sock_rs, "STATE"))
            assert st0["open"] is True
            tgeo = st0["tile_geometry"]

            def center_of(k: str) -> tuple[int, int]:
                x, y, w, h = tgeo[k]
                return x + w // 2, y + h // 2

            # 1) Hover over Record tile
            xt.move(*center_of("record"))
            time.sleep(0.12)
            st_hov = json.loads(ask_sock(sock_rs, "STATE"))
            xtest_checks["hover_record"] = st_hov["hover"] == ["record"]

            # 2) Click Instant Replay -> opens Replay drawer
            xt.click(*center_of("replay"))
            time.sleep(0.12)
            st_rep = json.loads(ask_sock(sock_rs, "STATE"))
            xtest_checks["open_replay_drawer"] = st_rep["drawer"] == "replay"
            tgeo = st_rep["tile_geometry"]

            # 3) Click Turn On inside Replay drawer -> replay=True + click-through splash
            xt.click(*center_of("replay_toggle"))
            time.sleep(0.12)
            st_rep2 = json.loads(ask_sock(sock_rs, "STATE"))
            xtest_checks["toggle_replay_on"] = st_rep2["replay"] is True
            xtest_checks["splash_clickthrough_shaped"] = (
                st_rep2["splash"]["visible"] is True and st_rep2["splash"]["x11_shaped"] is True
            )

            # 4) Click Presets pill -> opens FPS Cap drawer
            xt.click(*center_of("fps_cap_menu"))
            time.sleep(0.12)
            st_fps = json.loads(ask_sock(sock_rs, "STATE"))
            xtest_checks["open_fps_cap_drawer"] = st_fps["drawer"] == "fps_cap"
            tgeo = st_fps["tile_geometry"]

            # 5) Wheel burst (3 rapid Button4 events) on fps_cap_spin -> WheelCoalescer = +1 ONLY!
            spin_before = st_fps["fps_spin"]
            xt.wheel_burst(*center_of("fps_cap_spin"), button=4, count=3)
            time.sleep(0.12)
            st_spin = json.loads(ask_sock(sock_rs, "STATE"))
            xtest_checks["wheel_coalesced_3x_to_1"] = st_spin["fps_spin"] == spin_before + 1

            # 6) Click 120 FPS preset
            xt.click(*center_of("fps_cap_120"))
            time.sleep(0.12)
            st_120 = json.loads(ask_sock(sock_rs, "STATE"))
            xtest_checks["fps_cap_120_applied"] = st_120["fps_limit"] == 120

            # 7) Click V-Sync tile (Game -> Off -> On)
            xt.click(*center_of("vsync"))
            time.sleep(0.12)
            st_vs1 = json.loads(ask_sock(sock_rs, "STATE"))
            xt.click(*center_of("vsync"))
            time.sleep(0.12)
            st_vs2 = json.loads(ask_sock(sock_rs, "STATE"))
            xtest_checks["vsync_cycle"] = st_vs1["vsync"] == "off" and st_vs2["vsync"] == "on"

            # 8) Click HUD & Bench -> open HUD drawer -> click Detailed + Toggle HUD
            xt.click(*center_of("hud"))
            time.sleep(0.12)
            st_hud = json.loads(ask_sock(sock_rs, "STATE"))
            tgeo = st_hud["tile_geometry"]
            xt.click(*center_of("p_detailed"))
            time.sleep(0.12)
            xt.click(*center_of("toggle_hud"))
            time.sleep(0.15)
            st_hud2 = json.loads(ask_sock(sock_rs, "STATE"))
            xtest_checks["hud_drawer_preset_and_toggle"] = (
                st_hud["drawer"] == "hud"
                and st_hud2["hud_preset"] == "detailed"
                and st_hud2["hud_open"] is True
            )

            # 9) Click Mic button -> mutes mic
            mic_before = st_hud2["mic_muted"]
            xt.click(*center_of("mic"))
            time.sleep(0.12)
            st_mic = json.loads(ask_sock(sock_rs, "STATE"))
            xtest_checks["mic_toggle"] = st_mic["mic_muted"] != mic_before

            # 10) Escape closes drawer first, second Escape closes panel
            xt.key(0xFF1B)  # XK_Escape
            time.sleep(0.12)
            st_esc1 = json.loads(ask_sock(sock_rs, "STATE"))
            xt.key(0xFF1B)
            time.sleep(0.12)
            st_esc2 = json.loads(ask_sock(sock_rs, "STATE"))
            xtest_checks["escape_drawer_then_panel"] = (
                st_esc1["open"] is True and st_esc1["drawer"] is None and st_esc2["open"] is False
            )

            # Hide corner HUD & verify post-hide RSS drops back under budget
            ask_sock(sock_rs, "HUD_HIDE")
            time.sleep(0.25)
            rs_post_rss, rs_post_pss, _ = read_mem_mb(p_rs.pid)
        finally:
            xt.close()

        ask_sock(sock_rs, "QUIT")
        p_rs.wait(timeout=3.0)

        # =====================================================================
        # 2. CLI CONTRACT & READONLY GATE PARITY CHECKS
        # =====================================================================
        cli_checks: dict[str, bool] = {}
        env_cli = make_env(disp, tmp / "rs_cli", "dark", readonly=False, dry_run=True)

        def run_rs(*args: str, env_override: dict[str, str] | None = None) -> subprocess.CompletedProcess:
            return subprocess.run(
                ["prlimit", "--core=1:1", str(RUST_BIN), *args],
                env=env_override or env_cli,
                capture_output=True,
                text=True,
            )

        r_ver = run_rs("--version")
        cli_checks["version"] = r_ver.returncode == 0 and "nfua-overlay" in r_ver.stdout

        r_st = run_rs("--status")
        st_j = json.loads(r_st.stdout)
        cli_checks["status_json"] = (
            r_st.returncode == 0
            and st_j.get("replay") is False
            and "hud_preset" in st_j.get("settings", {})
        )

        r_get = run_rs("--get", "hud_preset")
        cli_checks["get_key"] = r_get.returncode == 0 and json.loads(r_get.stdout) == "pro"

        r_set = run_rs("--set", "hud_preset=minimal")
        r_get2 = run_rs("--get", "hud_preset")
        cli_checks["set_and_get_roundtrip"] = (
            r_set.returncode == 0 and json.loads(r_get2.stdout) == "minimal"
        )

        r_keys = run_rs("--keys", "--json")
        keys_j = json.loads(r_keys.stdout)
        cli_checks["keys_json"] = r_keys.returncode == 0 and len(keys_j) >= 40

        r_hud = run_rs("--hud")
        hud_j = json.loads(r_hud.stdout)
        cli_checks["hud_json"] = r_hud.returncode == 0 and "lines" in hud_j and hud_j.get("preset") == "minimal"

        r_hitems = run_rs("--hud-items")
        cli_checks["hud_items_json"] = r_hitems.returncode == 0 and len(json.loads(r_hitems.stdout)) == 44

        r_henv = run_rs("--hud-env", "pro")
        cli_checks["hud_env_pro"] = r_henv.returncode == 0 and "gpu_stats" in r_henv.stdout and "no_display" not in r_henv.stdout

        r_hk = run_rs("--hotkeys")
        cli_checks["hotkeys_json"] = r_hk.returncode == 0 and len(json.loads(r_hk.stdout)) == 10

        r_lo = run_rs("--launch-option")
        cli_checks["launch_option"] = r_lo.returncode == 0 and "%command%" in r_lo.stdout

        env_ro = make_env(disp, tmp / "rs_ro", "dark", readonly=True, dry_run=False)
        r_ro = run_rs("--set", "hud_preset=detailed", env_override=env_ro)
        cli_checks["readonly_refuses_set"] = r_ro.returncode != 0 and json.loads(r_ro.stdout).get("done") is False

        # =====================================================================
        # 3. COLD-START LATENCY + 200% HIDPI SIDE-BY-SIDE VISUAL CAPTURES
        # =====================================================================
        rs_cold_runs: list[float] = []
        for idx in range(5):
            ec = make_env(disp, tmp / f"rs_cold_{idx}", "dark", readonly=False, dry_run=True)
            sp = tmp / f"rs_cold_{idx}.png"
            out = subprocess.check_output(
                ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--dry-run", "--shot", str(sp)],
                env=ec,
                text=True,
            )
            rs_cold_runs.append(round(float(json.loads(out)["open_ms"]), 2))

        # Rust 200% HiDPI screenshots (Dark, Light, Dark+HUD drawer, Corner Splash, Corner HUD)
        rs_dark_png = raw_dir / "rs_panel_dark.png"
        rs_light_png = raw_dir / "rs_panel_light.png"
        rs_hud_drawer_png = raw_dir / "rs_panel_dark_drawer_hud.png"
        rs_splash_png = raw_dir / "rs_splash_dark.png"
        rs_hud_png = raw_dir / "rs_hud_dark.png"

        e_rs_d = make_env(disp, tmp / "rs_shot_dark", "dark", readonly=False, dry_run=True)
        e_rs_l = make_env(disp, tmp / "rs_shot_light", "light", readonly=False, dry_run=True)
        subprocess.check_output(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--dry-run", "--shot", str(rs_dark_png)],
            env=e_rs_d,
        )
        subprocess.check_output(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--dry-run", "--shot", str(rs_light_png)],
            env=e_rs_l,
        )
        subprocess.check_output(
            [
                "prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--dry-run",
                "--shot", str(rs_hud_drawer_png), "--drawer", "hud",
            ],
            env=e_rs_d,
        )
        subprocess.check_output(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--dry-run", "--shot-splash", str(rs_splash_png)],
            env=e_rs_d,
        )
        subprocess.check_output(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--dry-run", "--shot-hud", str(rs_hud_png)],
            env=e_rs_d,
        )

        # Python 200% HiDPI reference screenshots + RSS/cold-start/toggle-latency measurements
        py_dark_png = raw_dir / "py_panel_dark.png"
        py_light_png = raw_dir / "py_panel_light.png"
        py_hud_drawer_png = raw_dir / "py_panel_dark_drawer_hud.png"
        py_splash_png = raw_dir / "py_splash_dark.png"
        py_hud_png = raw_dir / "py_hud_dark.png"

        py_cold_ms = 0.0
        py_act_rss = py_act_pss = py_peak_rss = py_post_rss = py_post_pss = 0.0
        py_toggle_ms: list[float] = []

        for mode, dst_png in (("dark", py_dark_png), ("light", py_light_png)):
            e_py = make_env(disp, tmp / f"py_shot_{mode}", mode, readonly=False, dry_run=False)
            t0 = time.perf_counter()
            p_py = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_RUN)],
                env=e_py,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(p_py)
            sock_py = wait_sock(Path(e_py["XDG_RUNTIME_DIR"]))
            if mode == "dark":
                py_cold_ms = round((time.perf_counter() - t0) * 1000.0, 2)
            time.sleep(0.25)
            st_py = json.loads(ask_sock(sock_py, "STATE"))
            grab_crop(disp, dst_png, st_py["geometry"])

            if mode == "dark":
                py_act_rss, py_act_pss, py_peak_rss = read_mem_mb(p_py.pid)
                # Open HUD drawer
                for _ in range(5):
                    ask_sock(sock_py, "KEY Right")
                ask_sock(sock_py, "KEY Return")
                time.sleep(0.2)
                st_py_h = json.loads(ask_sock(sock_py, "STATE"))
                grab_crop(disp, py_hud_drawer_png, st_py_h["geometry"])

                # Hide panel -> measure post-hide RSS + toggle latency
                ask_sock(sock_py, "HIDE")
                time.sleep(0.2)
                py_post_rss, py_post_pss, _ = read_mem_mb(p_py.pid)

                for _ in range(5):
                    ts = time.perf_counter()
                    ask_sock(sock_py, "SHOW")
                    py_toggle_ms.append((time.perf_counter() - ts) * 1000.0)
                    ask_sock(sock_py, "HIDE")

                # Capture Python corner SplashCard
                ask_sock(
                    sock_py,
                    "SPLASH " + json.dumps({"kind": "replay_saved", "seconds": 120, "path": "/tmp/Game_Clip_2026.mkv"}),
                )
                time.sleep(0.2)
                st_sp = json.loads(ask_sock(sock_py, "STATE"))
                grab_crop(disp, py_splash_png, st_sp["splash"]["geometry"])

                # Capture Python HudPreview Pro HUD box
                capture_python_hud_box(disp, e_py, py_hud_png)

            try:
                ask_sock(sock_py, "QUIT")
            except Exception:
                pass
            p_py.wait(timeout=4.0)

        # Compose side-by-side 200% HiDPI proof PNGs
        compose_rows(
            [
                (
                    f"Python nfua-overlay (Dark) — Active {py_act_rss} MB RSS / {py_act_pss} MB PSS",
                    py_dark_png,
                    f"Rust nfua-overlay-rs (Dark) — Hidden {rs_hid_rss} MB | Active {rs_act_rss} MB RSS / {rs_act_pss} MB PSS",
                    rs_dark_png,
                ),
                (
                    "Python nfua-overlay (Light) — 200% HiDPI",
                    py_light_png,
                    "Rust nfua-overlay-rs (Light) — 200% HiDPI",
                    rs_light_png,
                ),
                (
                    "Python nfua-overlay — Inline HUD & Bench Drawer",
                    py_hud_drawer_png,
                    "Rust nfua-overlay-rs — Inline HUD & Bench Drawer",
                    rs_hud_drawer_png,
                ),
            ],
            OUT_DIR / "compare_overlay_panel.png",
        )

        compose_rows(
            [
                (
                    "Python SplashCard (Click-Through XShape Corner OSD)",
                    py_splash_png,
                    "Rust SplashOverlay (Click-Through XShape Corner OSD)",
                    rs_splash_png,
                ),
                (
                    "Python Performance HUD (HudPreview Pro)",
                    py_hud_png,
                    "Rust CornerHudOverlay (Live Click-Through Pro HUD)",
                    rs_hud_png,
                ),
            ],
            OUT_DIR / "compare_overlay_hud.png",
        )

        results = {
            "python": {
                "active_rss_mb": py_act_rss,
                "active_pss_mb": py_act_pss,
                "peak_rss_mb": py_peak_rss,
                "post_hide_rss_mb": py_post_rss,
                "post_hide_pss_mb": py_post_pss,
                "cold_start_ms": py_cold_ms,
                "toggle_p50_ms": pct(py_toggle_ms, 0.50),
                "toggle_p95_ms": pct(py_toggle_ms, 0.95),
            },
            "rust": {
                "binary_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
                "hidden_startup_rss_mb": rs_hid_rss,
                "hidden_startup_pss_mb": rs_hid_pss,
                "active_rss_mb": rs_act_rss,
                "active_pss_mb": rs_act_pss,
                "peak_rss_mb": rs_peak_rss,
                "post_hide_rss_mb": rs_post_rss,
                "post_hide_pss_mb": rs_post_pss,
                "idle_cpu_ticks_500ms": rs_idle_cpu_ticks,
                "cold_start_p50_ms": pct(rs_cold_runs, 0.50),
                "cold_start_p95_ms": pct(rs_cold_runs, 0.95),
                "first_lazy_open_ms": rs_first_open_ms,
                "toggle_p50_ms": pct(rs_toggle_ms, 0.50),
                "toggle_p95_ms": pct(rs_toggle_ms, 0.95),
            },
            "xtest_checks": xtest_checks,
            "xtest_passed": sum(1 for v in xtest_checks.values() if v),
            "xtest_total": len(xtest_checks),
            "cli_checks": cli_checks,
            "cli_passed": sum(1 for v in cli_checks.values() if v),
            "cli_total": len(cli_checks),
            "proofs": {
                "panel": str(OUT_DIR / "compare_overlay_panel.png"),
                "hud": str(OUT_DIR / "compare_overlay_hud.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))

        assert all(xtest_checks.values()), f"XTest check failed: {xtest_checks}"
        assert all(cli_checks.values()), f"CLI check failed: {cli_checks}"
        assert rs_hid_rss < 6.0, f"Hidden startup RSS {rs_hid_rss} MB >= 6.0 MB"
        assert rs_post_pss < 6.0, f"Post-hide PSS {rs_post_pss} MB >= 6.0 MB"
        assert rs_idle_cpu_ticks == 0, f"Non-zero idle CPU ticks: {rs_idle_cpu_ticks}"
        assert results["rust"]["toggle_p95_ms"] < 8.0, f"Toggle p95 {results['rust']['toggle_p95_ms']} ms >= 8 ms"
        return 0
    finally:
        for p in procs:
            reap(p)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
