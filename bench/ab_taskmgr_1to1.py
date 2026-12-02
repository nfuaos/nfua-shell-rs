#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency benchmark:
C++/Qt6 `nfua-taskmgr` (left) vs Rust `nfua-taskmgr-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on a private Xvfb display (:120..:195) with prlimit --core=1:1.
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
RUST_BIN = ROOT / "target/release/nfua-taskmgr-rs"
SNIP_BIN = ROOT / "target/release/nfua-snip-rs"
OUT_DIR = ROOT / "bench/out/taskmgr_1to1"


def find_cpp_bin() -> Path:
    found = shutil.which("nfua-taskmgr")
    if found:
        return Path(found)
    fallback = Path.home() / ".local/bin/nfua-taskmgr"
    if fallback.exists():
        return fallback
    raise SystemExit("C++ nfua-taskmgr binary not found")


def read_mem_kb(pid: int) -> tuple[float, float]:
    """Return (VmRSS_MB, PSS_MB) for pid."""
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
    for d in range(126, 195):
        if Path(f"/tmp/.X{d}-lock").exists():
            continue
        p = subprocess.Popen(
            ["Xvfb", f":{d}", "-screen", "0", "3840x2160x24", "-dpi", "192", "-noreset"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        p.kill()
        p.wait()
    raise RuntimeError("No free Xvfb display in :126..:194")


def make_env(display: str, tmp: Path, theme: str = "dark") -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/taskmgr").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/taskmgr/config.json").write_text(
        json.dumps({"themeMode": theme, "keepRunning": True})
    )
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCALE_FACTOR": "2",
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_TASKMGR_TEST": "1",
        "NFUA_TASKMGR_AUTOMATION": "1",
        "NFUA_TASKMGR_NO_KILL": "1",
    }
    return env


def ask_sock(sock_path: Path, line: str) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(3.0)
    s.connect(str(sock_path))
    s.sendall((line + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(4096)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def capture_window_crop(env: dict[str, str], out_png: Path) -> None:
    full = out_png.with_suffix(".full.png")
    subprocess.run(
        [str(SNIP_BIN), "--full", "--output", str(full)],
        env=env,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    im = Image.open(full).convert("RGB")
    # Crop non-black bounding box cleanly
    bbox = im.getbbox()
    if bbox:
        im = im.crop(bbox)
    im.save(out_png)
    full.unlink(missing_ok=True)


def compose_side_by_side(left_path: Path, right_path: Path, out_path: Path, left_lbl: str, right_lbl: str) -> None:
    l_im = Image.open(left_path).convert("RGB")
    r_im = Image.open(right_path).convert("RGB")
    # Match heights cleanly without distorting aspect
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
    cpp_bin = find_cpp_bin()
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-tm-"))
    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        # ------------------------------------------------------------------
        # 1. Measure Rust hidden idle RSS/PSS, open latency, active RSS/PSS,
        #    and post-hide RSS/PSS after dropping SHM + unloading NVML!
        # ------------------------------------------------------------------
        env_dark = make_env(disp, tmp / "rs_dark", "dark")
        sock = Path(env_dark["XDG_RUNTIME_DIR"]) / "tm-bench.sock"
        env_dark["NFUA_TASKMGR_SOCKET"] = str(sock)

        rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--hidden"],
            env=env_dark,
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
            time.sleep(0.03)
        time.sleep(1.2)
        rs_hidden_rss, rs_hidden_pss = read_mem_kb(rs.pid)

        # Open window & measure wake-to-paint latency
        t0 = time.monotonic()
        ask_sock(sock, "SHOW")
        open_wall_ms = round((time.monotonic() - t0) * 1000.0, 2)
        time.sleep(2.2)  # let 1 Hz samples populate charts & CPU/GPU
        st_rs = json.loads(ask_sock(sock, "STATUS"))
        rs_active_rss, rs_active_pss = read_mem_kb(rs.pid)

        # Capture Rust Dark shots directly from MIT-SHM (pixel-exact 200% HiDPI!)
        ask_sock(sock, "TAB processes")
        time.sleep(0.25)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_processes_dark.png'}")
        time.sleep(0.15)

        ask_sock(sock, "PERF cpu")
        time.sleep(1.2)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_perf_cpu.png'}")
        time.sleep(0.15)

        ask_sock(sock, "PERF gpu")
        time.sleep(0.6)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_perf_gpu.png'}")
        time.sleep(0.15)

        ask_sock(sock, "TAB details")
        time.sleep(0.25)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_details.png'}")
        time.sleep(0.15)

        ask_sock(sock, "TAB services")
        time.sleep(0.35)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_services.png'}")
        time.sleep(0.15)

        # Light theme shots (Processes + Performance CPU + App history + Options menu)
        # Seed isolated apphistory.json copy from real user history (read-only copy!) if present
        real_hist = Path.home() / ".local/share/nfua/taskmgr/apphistory.json"
        if real_hist.is_file():
            dst_hist = Path(env_dark["XDG_DATA_HOME"]) / "nfua/taskmgr/apphistory.json"
            dst_hist.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(real_hist, dst_hist)
        ask_sock(sock, "THEME light")
        ask_sock(sock, "TAB processes")
        time.sleep(0.25)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_processes_light.png'}")
        time.sleep(0.15)
        ask_sock(sock, "PERF cpu")
        time.sleep(0.35)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_perf_cpu_light.png'}")
        time.sleep(0.15)
        ask_sock(sock, "TAB history")
        time.sleep(0.35)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_apphistory_light.png'}")
        time.sleep(0.15)
        ask_sock(sock, "TAB users")
        time.sleep(0.35)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_users_light.png'}")
        time.sleep(0.15)
        ask_sock(sock, f"SHOT_OPTIONS_MENU {raw_dir / 'rs_options_menu_light.png'}")
        time.sleep(0.15)

        # Summary View & Narrow Resize Mode (460x680) proof captures!
        ask_sock(sock, "PERF cpu")
        time.sleep(0.25)
        ask_sock(sock, "SUMMARY 1")
        time.sleep(0.25)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_summary_light.png'}")
        time.sleep(0.15)
        ask_sock(sock, "SUMMARY 0")
        time.sleep(0.20)
        ask_sock(sock, "RESIZE 460 680")
        time.sleep(0.25)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_narrow_light.png'}")
        time.sleep(0.15)
        ask_sock(sock, "RESIZE 920 660")
        time.sleep(0.20)

        # Live uncomposited Xvfb submenu sweep proof: open Options menu, sweep Theme -> Font -> Text size -> Network units,
        # capture the ACTUAL live framebuffer via `import -window root` to prove ZERO overlapping/ghost submenus!
        st_opt = json.loads(ask_sock(sock, "STATUS"))
        opt_r = st_opt["rects"]["menus"].get("1")
        if opt_r:
            import ctypes
            libx11 = ctypes.CDLL("libX11.so.6")
            libxtst = ctypes.CDLL("libXtst.so.6")
            libx11.XOpenDisplay.restype = ctypes.c_void_p
            dpy = libx11.XOpenDisplay(disp.encode())
            if dpy:
                wx = int(st_opt["win_x"])
                wy = int(st_opt["win_y"])
                ox = wx + int(opt_r[0]) + int(opt_r[2]) // 2
                oy = wy + int(opt_r[1]) + int(opt_r[3]) // 2
                my0 = wy + int(opt_r[1]) + int(opt_r[3])
                # Click Options
                libxtst.XTestFakeMotionEvent(dpy, -1, ox, oy, 0)
                libxtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
                libxtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
                libx11.XFlush(dpy)
                time.sleep(0.12)
                # Sweep Theme -> Font -> Text size -> Network units (stop on Network units!)
                for y_off in (425, 478, 530, 582):
                    libxtst.XTestFakeMotionEvent(dpy, -1, wx + int(opt_r[0]) + 80, my0 + y_off, 0)
                    libx11.XFlush(dpy)
                    time.sleep(0.09)
                # Capture the live X11 framebuffer via nfua-snip-rs to prove ZERO ghost/stacked submenus!
                raw_sweep = raw_dir / "rs_submenu_sweep_root.png"
                capture_window_crop(env_dark, raw_sweep)
                # Dismiss cleanly by clicking outside menu
                libxtst.XTestFakeMotionEvent(dpy, -1, wx + 10, wy + 10, 0)
                libxtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
                libxtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
                libx11.XFlush(dpy)
                libx11.XCloseDisplay(dpy)
                time.sleep(0.12)
                if raw_sweep.is_file():
                    sw_im = Image.open(raw_sweep).convert("RGB")
                    # Crop cleanly around the Options menu + active Network units submenu (top-left 1400x920)
                    sw_im = sw_im.crop((0, 0, min(1400, sw_im.width), min(920, sw_im.height)))
                    sw_im.save(OUT_DIR / "submenu_no_overlap.png")

        # Hide -> drop SHM + unload NVML -> measure post-hide RSS/PSS!
        ask_sock(sock, "HIDE")
        time.sleep(0.4)
        rs_post_hide_rss, rs_post_hide_pss = read_mem_kb(rs.pid)

        ask_sock(sock, "QUIT")
        reap(rs)

        # ------------------------------------------------------------------
        # 2. Measure & capture C++/Qt6 reference on the same private Xvfb
        # ------------------------------------------------------------------
        env_cpp_dark = make_env(disp, tmp / "cpp_dark", "dark")
        cpp = subprocess.Popen(
            ["prlimit", "--core=1:1", str(cpp_bin), "--hidden"],
            env=env_cpp_dark,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(cpp)
        time.sleep(1.5)
        cpp_hidden_rss, cpp_hidden_pss = read_mem_kb(cpp.pid)

        subprocess.run([str(cpp_bin)], env=env_cpp_dark, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        time.sleep(2.4)
        cpp_active_rss, cpp_active_pss = read_mem_kb(cpp.pid)

        capture_window_crop(env_cpp_dark, raw_dir / "cpp_processes_dark.png")

        subprocess.run([str(cpp_bin), "--test", "tab performance"], env=env_cpp_dark, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        time.sleep(1.2)
        capture_window_crop(env_cpp_dark, raw_dir / "cpp_perf_cpu.png")

        # Switch C++ Performance sidebar to GPU 0 via tabcmd select gpu
        r_gpu = subprocess.run([str(cpp_bin), "--test", "tabcmd select gpu"], env=env_cpp_dark, capture_output=True, text=True)
        if '"ok":true' not in r_gpu.stdout:
            subprocess.run([str(cpp_bin), "--test", "tabcmd select gpu:0"], env=env_cpp_dark, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        time.sleep(0.8)
        capture_window_crop(env_cpp_dark, raw_dir / "cpp_perf_gpu.png")

        subprocess.run([str(cpp_bin), "--test", "tab details"], env=env_cpp_dark, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        time.sleep(0.5)
        capture_window_crop(env_cpp_dark, raw_dir / "cpp_details.png")

        subprocess.run([str(cpp_bin), "--test", "tab services"], env=env_cpp_dark, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        time.sleep(0.5)
        capture_window_crop(env_cpp_dark, raw_dir / "cpp_services.png")

        subprocess.run([str(cpp_bin), "--quit"], env=env_cpp_dark, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        reap(cpp)

        # C++ Light theme captures (Processes + Performance CPU + App history + Options menu)
        env_cpp_light = make_env(disp, tmp / "cpp_light", "light")
        if real_hist.is_file():
            dst_ch = Path(env_cpp_light["XDG_DATA_HOME"]) / "nfua/taskmgr/apphistory.json"
            dst_ch.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(real_hist, dst_ch)
        cpp_l = subprocess.Popen(
            ["prlimit", "--core=1:1", str(cpp_bin)],
            env=env_cpp_light,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(cpp_l)
        time.sleep(2.4)
        capture_window_crop(env_cpp_light, raw_dir / "cpp_processes_light.png")
        subprocess.run([str(cpp_bin), "--test", "tab performance"], env=env_cpp_light, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        time.sleep(1.2)
        capture_window_crop(env_cpp_light, raw_dir / "cpp_perf_cpu_light.png")
        subprocess.run([str(cpp_bin), "--test", "tab history"], env=env_cpp_light, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        time.sleep(0.6)
        capture_window_crop(env_cpp_light, raw_dir / "cpp_apphistory_light.png")
        subprocess.run([str(cpp_bin), "--test", "tab users"], env=env_cpp_light, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        time.sleep(0.7)
        capture_window_crop(env_cpp_light, raw_dir / "cpp_users_light.png")
        subprocess.run([str(cpp_bin), "--test", f"menushot Options {raw_dir / 'cpp_options_menu_light.png'}"], env=env_cpp_light, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        time.sleep(0.25)
        subprocess.run([str(cpp_bin), "--quit"], env=env_cpp_light, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        reap(cpp_l)

        # ------------------------------------------------------------------
        # 3. Compose ALL 5 200% HiDPI Side-by-Side Comparison PNGs!
        # ------------------------------------------------------------------
        compose_side_by_side(
            raw_dir / "cpp_processes_dark.png",
            raw_dir / "rs_processes_dark.png",
            OUT_DIR / "compare_processes_dark.png",
            f"C++/Qt6 nfua-taskmgr (Dark — active {cpp_active_rss:.1f} MB RSS)",
            f"Rust nfua-taskmgr-rs 1:1 (Dark — hidden {rs_hidden_rss:.1f} MB / active {rs_active_rss:.1f} MB RSS)",
        )
        compose_side_by_side(
            raw_dir / "cpp_processes_light.png",
            raw_dir / "rs_processes_light.png",
            OUT_DIR / "compare_processes_light.png",
            "C++/Qt6 nfua-taskmgr (Light Mode, 200% HiDPI)",
            "Rust nfua-taskmgr-rs 1:1 (Light Mode, 200% HiDPI)",
        )
        compose_side_by_side(
            raw_dir / "cpp_perf_cpu.png",
            raw_dir / "rs_perf_cpu.png",
            OUT_DIR / "compare_performance_cpu.png",
            "C++/Qt6 Performance > CPU (Dark, 200% HiDPI)",
            "Rust Performance > CPU (Dark, Arial 24px, 200% HiDPI)",
        )
        compose_side_by_side(
            raw_dir / "cpp_perf_cpu_light.png",
            raw_dir / "rs_perf_cpu_light.png",
            OUT_DIR / "compare_performance_cpu_light.png",
            "C++/Qt6 Performance > CPU (Light, 200% HiDPI)",
            "Rust Performance > CPU (Light, Arial 24px, 4x10 grid, drag-reorder)",
        )
        compose_side_by_side(
            raw_dir / "cpp_apphistory_light.png",
            raw_dir / "rs_apphistory_light.png",
            OUT_DIR / "compare_apphistory_light.png",
            "C++/Qt6 App history (Light, 200% HiDPI)",
            "Rust App history 1:1 (Light, apphistory.json, icons, 5 cols)",
        )
        if (raw_dir / "cpp_users_light.png").is_file() and (raw_dir / "rs_users_light.png").is_file():
            compose_side_by_side(
                raw_dir / "cpp_users_light.png",
                raw_dir / "rs_users_light.png",
                OUT_DIR / "compare_users_light.png",
                "C++/Qt6 Users Tab (Light, 200% HiDPI)",
                "Rust Users Tab 1:1 (Light, Active Session, 2-Row Header, Heatmap, Icons)",
            )
        if (raw_dir / "rs_summary_light.png").is_file() and (raw_dir / "rs_narrow_light.png").is_file():
            compose_side_by_side(
                raw_dir / "rs_summary_light.png",
                raw_dir / "rs_narrow_light.png",
                OUT_DIR / "summary_and_narrow_modes.png",
                "Rust Summary View (Double-Click Performance)",
                "Rust Narrow Resize Mode (4px Color Bars, Reflowed Stats, < | > Tabs)",
            )
        # Side-by-side close-up of Performance Sidebar mini-graphs (1px border, 12pt titles, dashed Ethernet Send)
        if (raw_dir / "cpp_perf_cpu_light.png").is_file() and (raw_dir / "rs_perf_cpu_light.png").is_file():
            c_im = Image.open(raw_dir / "cpp_perf_cpu_light.png").convert("RGB")
            r_im = Image.open(raw_dir / "rs_perf_cpu_light.png").convert("RGB")
            c_side = c_im.crop((0, 0, min(520, c_im.width), c_im.height))
            r_side = r_im.crop((0, 0, min(520, r_im.width), r_im.height))
            c_side.save(raw_dir / "cpp_side_crop.png")
            r_side.save(raw_dir / "rs_side_crop.png")
            compose_side_by_side(
                raw_dir / "cpp_side_crop.png",
                raw_dir / "rs_side_crop.png",
                OUT_DIR / "compare_sidebar_graphs.png",
                "C++/Qt6 Performance Sidebar (200%)",
                "Rust 1:1 Sidebar (1px border, 12pt titles, dashed Net)",
            )
        if (raw_dir / "cpp_options_menu_light.png").is_file() and (raw_dir / "rs_options_menu_light.png").is_file():
            compose_side_by_side(
                raw_dir / "cpp_options_menu_light.png",
                raw_dir / "rs_options_menu_light.png",
                OUT_DIR / "compare_options_menu.png",
                "C++/Qt6 Options Menu",
                "Rust 1:1 Options Menu",
            )
        compose_side_by_side(
            raw_dir / "cpp_perf_gpu.png",
            raw_dir / "rs_perf_gpu.png",
            OUT_DIR / "compare_performance_gpu.png",
            "C++/Qt6 Performance > GPU 0 (200% HiDPI)",
            "Rust Performance > GPU 0 — Live Lazy NVML (200% HiDPI)",
        )

        # Compose 2x2 Details + Services side-by-side!
        d_cpp = Image.open(raw_dir / "cpp_details.png").convert("RGB")
        d_rs = Image.open(raw_dir / "rs_details.png").convert("RGB")
        s_cpp = Image.open(raw_dir / "cpp_services.png").convert("RGB")
        s_rs = Image.open(raw_dir / "rs_services.png").convert("RGB")
        pad, hdr = 20, 48
        col1_w = max(d_cpp.width, s_cpp.width)
        col2_w = max(d_rs.width, s_rs.width)
        row1_h = max(d_cpp.height, d_rs.height)
        row2_h = max(s_cpp.height, s_rs.height)
        grid = Image.new("RGB", (col1_w + col2_w + pad * 3, row1_h + row2_h + hdr * 2 + pad * 3), (16, 18, 22))
        dr = ImageDraw.Draw(grid)
        try:
            fnt = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 22)
        except OSError:
            fnt = ImageFont.load_default()
        dr.text((pad, 12), "C++/Qt6 — Details", fill=(235, 235, 240), font=fnt)
        dr.text((pad * 2 + col1_w, 12), "Rust 1:1 — Details", fill=(90, 210, 255), font=fnt)
        grid.paste(d_cpp, (pad, hdr))
        grid.paste(d_rs, (pad * 2 + col1_w, hdr))
        y2 = hdr + row1_h + pad
        dr.text((pad, y2 + 12), "C++/Qt6 — Services", fill=(235, 235, 240), font=fnt)
        dr.text((pad * 2 + col1_w, y2 + 12), "Rust 1:1 — Services", fill=(90, 210, 255), font=fnt)
        grid.paste(s_cpp, (pad, y2 + hdr))
        grid.paste(s_rs, (pad * 2 + col1_w, y2 + hdr))
        grid.save(OUT_DIR / "compare_details_services.png")

        results = {
            "display": disp,
            "scale": "200% (3840x2160, 192 DPI)",
            "rust": {
                "hidden_startup_rss_mb": rs_hidden_rss,
                "hidden_startup_pss_mb": rs_hidden_pss,
                "active_rss_mb": rs_active_rss,
                "active_pss_mb": rs_active_pss,
                "post_hide_rss_mb": rs_post_hide_rss,
                "post_hide_pss_mb": rs_post_hide_pss,
                "open_wall_ms": open_wall_ms,
                "open_internal_ms": round(float(st_rs.get("open_ms", 0.0)), 2),
                "gpu_name": st_rs.get("gpu_name"),
                "disk_count": st_rs.get("disk_count"),
            },
            "cpp_reference": {
                "hidden_rss_mb": cpp_hidden_rss,
                "hidden_pss_mb": cpp_hidden_pss,
                "active_rss_mb": cpp_active_rss,
                "active_pss_mb": cpp_active_pss,
            },
            "screenshots": [
                str(OUT_DIR / "compare_processes_dark.png"),
                str(OUT_DIR / "compare_processes_light.png"),
                str(OUT_DIR / "compare_performance_cpu.png"),
                str(OUT_DIR / "compare_performance_gpu.png"),
                str(OUT_DIR / "compare_details_services.png"),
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
