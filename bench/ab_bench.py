#!/usr/bin/env python3
"""Reproducible A/B benchmark harness: Python nfua-osd vs Rust nfua-osd-rs.

Runs both implementations strictly inside a private hidden Xvfb (:120..:199,
3840x2160x24, 200% HiDPI scale, prlimit --core=1:1, isolated HOME & XDG dirs,
stubbed audio tools, zero interaction with :0 or live user config).

Measures:
  - Binary / runtime size
  - Cold start latency to PING -> PONG (ms)
  - Idle VmRSS, PSS (smaps_rollup), and Peak RSS (VmHWM) after startup & after 10 triggers
  - Wake-to-paint trigger latency (p50 & p95 over 20 triggers, ms)
  - Leftover subprocess count (idle & after hide)
  - Side-by-side 200% HiDPI PNGs (Volume 40, Muted, Brightness 60 — Dark + Light)
"""

import argparse
import json
import os
import shutil
import signal
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from PIL import Image, ImageDraw, ImageChops

REPO_ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = REPO_ROOT / "bench" / "out" / "osd"


def pick_free_display(lo=120, hi=199):
    for n in range(lo, hi + 1):
        if not os.path.exists(f"/tmp/.X{n}-lock") and not os.path.exists(f"/tmp/.X11-unix/X{n}"):
            return n
    raise RuntimeError(f"No free X display in :{lo}..:{hi}")


def proc_has_env(pid, key, value):
    try:
        raw = Path(f"/proc/{pid}/environ").read_bytes()
    except OSError:
        return False
    needle = f"{key}={value}".encode()
    return needle in raw.split(b"\x00")


def safe_kill_pid(pid, display=None, runtime_dir=None):
    if pid <= 1:
        return
    if display is not None and not proc_has_env(pid, "DISPLAY", display):
        # Xvfb itself doesn't have DISPLAY in its own environ; check cmdline for Xvfb.
        try:
            cmdline = Path(f"/proc/{pid}/cmdline").read_bytes()
        except OSError:
            return
        if b"Xvfb" not in cmdline or display.encode() not in cmdline:
            if runtime_dir is None or not proc_has_env(pid, "XDG_RUNTIME_DIR", str(runtime_dir)):
                return
    try:
        os.kill(pid, signal.SIGTERM)
    except OSError:
        return
    deadline = time.monotonic() + 2.0
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except OSError:
            return
        time.sleep(0.02)
    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass


def ask_socket(sock_path, message, timeout=2.5):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        s.settimeout(0.3)
        s.connect(str(sock_path))
    except OSError:
        s.close()
        return None
    try:
        s.settimeout(timeout)
        s.sendall((message.rstrip("\n") + "\n").encode("utf-8"))
        buf = b""
        while b"\n" not in buf:
            chunk = s.recv(65536)
            if not chunk:
                break
            buf += chunk
        return buf.split(b"\n", 1)[0].decode("utf-8", "replace")
    except OSError:
        return ""
    finally:
        s.close()


def read_memory_kb(pid):
    """Read VmRSS, VmHWM from /proc/<pid>/status and Pss from /proc/<pid>/smaps_rollup."""
    vm_rss = 0
    vm_hwm = 0
    pss = 0
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                vm_rss = int(line.split()[1])
            elif line.startswith("VmHWM:"):
                vm_hwm = int(line.split()[1])
    except OSError:
        pass
    try:
        for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if line.startswith("Pss:"):
                pss = int(line.split()[1])
                break
    except OSError:
        pass
    return {"vm_rss_kb": vm_rss, "pss_kb": pss, "vm_hwm_kb": vm_hwm}


def count_descendant_processes(root_pid):
    """Count all living descendant processes (subprocesses) of root_pid."""
    children_map = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        p = int(entry)
        try:
            stat_txt = Path(f"/proc/{p}/stat").read_text()
            after = stat_txt.rsplit(")", 1)[1].split()
            state = after[0]
            ppid = int(after[1])
            if state not in ("Z", "X"):
                children_map.setdefault(ppid, []).append(p)
        except (OSError, IndexError, ValueError):
            continue
    seen = []
    stack = list(children_map.get(root_pid, []))
    while stack:
        cur = stack.pop()
        seen.append(cur)
        stack.extend(children_map.get(cur, []))
    return len(seen)


def capture_xwd_crop(display, rect):
    """Capture root window on private DISPLAY via xwd and crop rect (x, y, w, h) into PIL RGB."""
    raw = subprocess.check_output(
        ["xwd", "-root", "-silent", "-display", display],
        stderr=subprocess.DEVNULL,
        timeout=5,
    )
    # XWD v7 big-endian header: 25 uint32 fields (100 bytes).
    hdr = struct.unpack(">25I", raw[:100])
    header_size = hdr[0]
    file_version = hdr[1]
    if file_version != 7:
        raise RuntimeError(f"Unexpected XWD version {file_version}")
    pixmap_width = hdr[4]
    pixmap_height = hdr[5]
    bytes_per_line = hdr[12]
    bits_per_pixel = hdr[11]
    ncolors = hdr[19]
    # XWDColor is 12 bytes (u32 pixel, u16 r, u16 g, u16 b, u8 flags, u8 pad).
    pixel_offset = header_size + ncolors * 12
    pixel_data = raw[pixel_offset:]

    if bits_per_pixel == 32:
        img = Image.frombytes(
            "RGB",
            (pixmap_width, pixmap_height),
            pixel_data,
            "raw",
            "BGRX",
            bytes_per_line,
            1,
        )
    elif bits_per_pixel == 24:
        img = Image.frombytes(
            "RGB",
            (pixmap_width, pixmap_height),
            pixel_data,
            "raw",
            "BGR",
            bytes_per_line,
            1,
        )
    else:
        raise RuntimeError(f"Unsupported XWD bpp: {bits_per_pixel}")

    x, y, w, h = rect
    return img.crop((x, y, x + w, y + h))


def create_audio_stubs(stub_dir):
    """Create non-invasive fake wpctl & pactl scripts so real audio is never touched."""
    stub_dir.mkdir(parents=True, exist_ok=True)
    state_file = stub_dir / "volume_state"
    state_file.write_text("Volume: 0.40\n")
    wpctl = stub_dir / "wpctl"
    wpctl.write_text(f"#!/bin/sh\ncat '{state_file}'\n")
    wpctl.chmod(0o755)
    pactl = stub_dir / "pactl"
    pactl.write_text(
        "#!/bin/sh\n"
        "if [ \"$1\" = \"subscribe\" ]; then sleep 60; exit 0; fi\n"
        "if [ \"$1\" = \"get-sink-volume\" ]; then echo 'Volume: front-left: 26214 / 40% / -23 dB'; exit 0; fi\n"
        "if [ \"$1\" = \"get-sink-mute\" ]; then echo 'Mute: no'; exit 0; fi\n"
        "exit 0\n"
    )
    pactl.chmod(0o755)
    return wpctl, pactl, state_file


class HiddenDisplay:
    def __init__(self):
        self.disp_num = pick_free_display(120, 199)
        self.display = f":{self.disp_num}"
        self.proc = None

    def __enter__(self):
        self.proc = subprocess.Popen(
            [
                "prlimit",
                "--core=1:1",
                "Xvfb",
                self.display,
                "-screen",
                "0",
                "3840x2160x24",
                "-nolisten",
                "tcp",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        sock = f"/tmp/.X11-unix/X{self.disp_num}"
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            if os.path.exists(sock):
                return self
            if self.proc.poll() is not None:
                raise RuntimeError("Xvfb exited unexpectedly")
            time.sleep(0.02)
        raise RuntimeError("Timed out waiting for Xvfb socket")

    def __exit__(self, *exc):
        if self.proc is not None:
            safe_kill_pid(self.proc.pid, display=self.display)
            try:
                self.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        # Verify zero leftover Xvfb on this display.
        out = subprocess.run(["pgrep", "-af", f"Xvfb {self.display}"], capture_output=True, text=True)
        leftover = [l for l in out.stdout.splitlines() if f"Xvfb {self.display}" in l]
        if leftover:
            raise RuntimeError(f"Leftover Xvfb on {self.display}: {leftover}")


def make_env(display, sandbox_root, sock_path, stub_wpctl, stub_pactl):
    home = sandbox_root / "home"
    cfg = sandbox_root / "config"
    run = sandbox_root / "runtime"
    cache = sandbox_root / "cache"
    for d in (home, cfg, run, cache):
        d.mkdir(parents=True, exist_ok=True)
    # Match user's desktop font smoothing setting ("off") and default dark theme.
    shell_dir = cfg / "nfua" / "shell"
    shell_dir.mkdir(parents=True, exist_ok=True)
    (shell_dir / "theme.json").write_text(json.dumps({"apps": "dark", "shell": "dark"}))
    (shell_dir / "fonts.json").write_text(json.dumps({"smoothing": "off"}))
    # Point to the same system sans-serif family for clean parity.
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_RUNTIME_DIR": str(run),
        "XDG_CACHE_HOME": str(cache),
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_SCALE_FACTOR": "2",
        "GDK_SCALE": "2",
        "NFUA_HARNESS": "1",
        "NFUA_HIDDEN_DISPLAY": display,
        "NFUA_OSD_SERVER": str(sock_path),
        "NFUA_OSD_CONFIG": str(cfg / "nfua" / "osd" / "config.json"),
        "NFUA_SHELL_THEME_FILE": str(shell_dir / "theme.json"),
        "NFUA_SHELL_FONTS_FILE": str(shell_dir / "fonts.json"),
        "NFUA_SHELL_FONT_SMOOTHING": "off",
        "NFUA_OSD_WPCTL": str(stub_wpctl),
        "NFUA_OSD_PACTL": str(stub_pactl),
        "NFUA_OSD_MEDIA_STUB": str(sandbox_root / "media-stub"),
    }
    return env, shell_dir / "theme.json", run


def start_daemon(argv, env, sock_path):
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        ["prlimit", "--core=1:1"] + argv,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        r = ask_socket(sock_path, "PING", timeout=0.5)
        if r == "PONG":
            cold_ms = (time.perf_counter() - t0) * 1000.0
            return proc, cold_ms
        if proc.poll() is not None:
            err = proc.stderr.read().decode("utf-8", "replace")
            raise RuntimeError(f"Daemon exited early ({proc.returncode}): {err}")
        time.sleep(0.001)
    safe_kill_pid(proc.pid, display=env["DISPLAY"], runtime_dir=env["XDG_RUNTIME_DIR"])
    raise RuntimeError(f"Daemon did not reply PONG within 10s: {argv}")


def stop_daemon(proc, sock_path, env):
    ask_socket(sock_path, "QUIT", timeout=1.0)
    try:
        proc.wait(timeout=3.0)
    except subprocess.TimeoutExpired:
        safe_kill_pid(proc.pid, display=env["DISPLAY"], runtime_dir=env["XDG_RUNTIME_DIR"])
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def benchmark_candidate(name, argv, display, tmp_root, stub_wpctl, stub_pactl, stub_state):
    print(f"=== Benchmarking {name} ===", flush=True)
    stub_state.write_text("Volume: 0.40\n")
    sandbox = tmp_root / name
    sock_path = sandbox / "runtime" / f"{name}.sock"
    env, theme_file, runtime_dir = make_env(display, sandbox, sock_path, stub_wpctl, stub_pactl)

    # 1. Measure cold start (5 runs)
    cold_starts = []
    for i in range(5):
        p, ms = start_daemon(argv, env, sock_path)
        cold_starts.append(ms)
        stop_daemon(p, sock_path, env)
        time.sleep(0.05)

    # 2. Long-lived run for RSS, latency, subprocesses, and screenshots
    proc, _ = start_daemon(argv, env, sock_path)
    try:
        time.sleep(0.4)
        mem_idle_start = read_memory_kb(proc.pid)
        subprocs_idle_start = count_descendant_processes(proc.pid)

        # 3. 20 triggers latency (alternating volume & brightness)
        latencies = []
        mem_after_10 = None
        for i in range(20):
            if i % 2 == 0:
                lvl = 20 + (i * 4) % 80
                cmd = f"SHOW volume {lvl} 0"
            else:
                lvl = 10 + (i * 5) % 90
                cmd = f"SHOW brightness {lvl}"
            t0 = time.perf_counter()
            r = ask_socket(sock_path, cmd, timeout=2.5)
            # Also confirm STATUS reflects visible to ensure event loop processed & painted
            st_raw = ask_socket(sock_path, "STATUS", timeout=2.5)
            dt_ms = (time.perf_counter() - t0) * 1000.0
            if r != "OK" or not st_raw:
                raise RuntimeError(f"{name}: trigger {i} failed: r={r!r}")
            latencies.append(dt_ms)
            if i == 9:
                mem_after_10 = read_memory_kb(proc.pid)

        # Hide and wait briefly to measure settled idle memory and subprocesses
        ask_socket(sock_path, "HIDE", timeout=2.0)
        time.sleep(0.3)
        mem_after_hide = read_memory_kb(proc.pid)
        subprocs_after_hide = count_descendant_processes(proc.pid)

        # 4. Capture 200% HiDPI screenshots (Dark + Light x Vol40, Muted, Brightness60, Media Wide)
        media_dir = Path(env["NFUA_OSD_MEDIA_STUB"])
        media_dir.mkdir(parents=True, exist_ok=True)
        cover_path = media_dir / "cover.png"
        # Synthesize a crisp 64x64 geometric album cover PNG for identical A/B comparison.
        cover = Image.new("RGB", (64, 64), (24, 90, 165))
        cdraw = ImageDraw.Draw(cover)
        cdraw.ellipse((10, 10, 54, 54), fill=(240, 180, 50), outline=(255, 255, 255), width=2)
        cdraw.ellipse((26, 26, 38, 38), fill=(24, 90, 165))
        cover.save(cover_path)

        shots = {}
        scenarios = [
            ("vol40", "SHOW volume 40 0", False),
            ("muted", "SHOW volume 40 1", False),
            ("bright60", "SHOW brightness 60", False),
            ("media", "SHOW volume 40 0", True),
        ]
        for mode in ("dark", "light"):
            theme_file.write_text(json.dumps({"apps": mode, "shell": mode}))
            # Hide before switching theme so both daemons re-read theme cleanly on show
            ask_socket(sock_path, "HIDE", timeout=2.0)
            time.sleep(0.15)
            for tag, wire_cmd, with_media in scenarios:
                media_json = media_dir / "media.json"
                if with_media:
                    media_json.write_text(
                        json.dumps(
                            [
                                {
                                    "bus": "org.mpris.MediaPlayer2.player",
                                    "name": "Music Player",
                                    "status": "Playing",
                                    "title": "Midnight Drive",
                                    "artist": "Synthwave Collective",
                                    "art": f"file://{cover_path}",
                                    "can_prev": True,
                                    "can_next": True,
                                    "can_play": True,
                                }
                            ]
                        )
                    )
                elif media_json.exists():
                    media_json.unlink()

                if tag == "muted":
                    stub_state.write_text("Volume: 0.40 [MUTED]\n")
                else:
                    stub_state.write_text("Volume: 0.40\n")
                ask_socket(sock_path, "HIDE", timeout=2.0)
                time.sleep(0.05)
                ask_socket(sock_path, wire_cmd, timeout=2.5)
                # Give Qt/X11 a brief moment to complete paint & flush (and Python's 150ms media fetch)
                time.sleep(0.30 if with_media else 0.20)
                st = json.loads(ask_socket(sock_path, "STATUS", timeout=2.5))
                geo = st["geometry"]
                img = capture_xwd_crop(display, tuple(geo))
                shots[f"{mode}_{tag}"] = img
                img.save(OUT_DIR / f"{name}_{mode}_{tag}.png")

        if (media_dir / "media.json").exists():
            (media_dir / "media.json").unlink()
        ask_socket(sock_path, "HIDE", timeout=2.0)
    finally:
        stop_daemon(proc, sock_path, env)

    lat_sorted = sorted(latencies)
    p50 = statistics.median(lat_sorted)
    p95 = lat_sorted[min(len(lat_sorted) - 1, int(round(0.95 * (len(lat_sorted) - 1))))]

    return {
        "name": name,
        "cold_start_ms": {
            "median": round(statistics.median(cold_starts), 2),
            "min": round(min(cold_starts), 2),
            "max": round(max(cold_starts), 2),
            "samples": [round(x, 2) for x in cold_starts],
        },
        "memory_idle_start": mem_idle_start,
        "memory_after_10_triggers": mem_after_10,
        "memory_after_hide": mem_after_hide,
        "trigger_latency_ms": {
            "p50": round(p50, 2),
            "p95": round(p95, 2),
            "min": round(min(lat_sorted), 2),
            "max": round(max(lat_sorted), 2),
        },
        "subprocesses_idle_start": subprocs_idle_start,
        "subprocesses_after_hide": subprocs_after_hide,
    }, shots


def mean_abs_diff(img_a, img_b):
    if img_a.size != img_b.size:
        return None
    diff = ImageChops.difference(img_a, img_b)
    data = list(diff.get_flattened_data() if hasattr(diff, "get_flattened_data") else diff.getdata())
    total = sum(r + g + b for (r, g, b) in data)
    return round(total / (len(data) * 3.0), 2)


def compose_comparison_sheet(py_shots, rs_shots, mode, out_path):
    """Build a crisp side-by-side comparison PNG for a theme mode (dark/light)."""
    tags = [("vol40", "Volume 40"), ("muted", "Muted"), ("bright60", "Brightness 60")]
    card_w, card_h = py_shots[f"{mode}_vol40"].size
    pad = 24
    header_h = 38
    sub_h = 24
    pair_w = card_w * 2 + 16
    total_w = pad + len(tags) * (pair_w + pad)
    total_h = header_h + sub_h + card_h + pad * 2

    bg = (18, 18, 18) if mode == "dark" else (230, 230, 230)
    fg = (240, 240, 240) if mode == "dark" else (20, 20, 20)
    dim = (170, 170, 170) if mode == "dark" else (90, 90, 90)

    canvas = Image.new("RGB", (total_w, total_h), bg)
    draw = ImageDraw.Draw(canvas)
    draw.text((pad, 10), f"NFUA OSD A/B (200% HiDPI) - {mode.upper()} MODE  [Left: Python | Right: Rust]", fill=fg)

    for idx, (tag, label) in enumerate(tags):
        x0 = pad + idx * (pair_w + pad)
        y0 = header_h + sub_h
        draw.text((x0, header_h), f"{label}  (Py vs Rs)", fill=dim)
        canvas.paste(py_shots[f"{mode}_{tag}"], (x0, y0))
        canvas.paste(rs_shots[f"{mode}_{tag}"], (x0 + card_w + 16, y0))

    canvas.save(out_path)


def compose_media_comparison(py_shots, rs_shots, out_path):
    """Build a crisp 200% HiDPI side-by-side comparison PNG for the wide MPRIS media OSD (Dark + Light)."""
    card_w, card_h = py_shots["dark_media"].size
    pad = 24
    header_h = 34
    sub_h = 22
    row_h = header_h + sub_h + card_h + pad
    total_w = pad * 2 + card_w * 2 + 24
    total_h = row_h * 2 + pad

    canvas = Image.new("RGB", (total_w, total_h), (24, 24, 24))
    for ridx, mode in enumerate(("dark", "light")):
        y_base = ridx * row_h
        bg = (18, 18, 18) if mode == "dark" else (230, 230, 230)
        fg = (240, 240, 240) if mode == "dark" else (20, 20, 20)
        dim = (170, 170, 170) if mode == "dark" else (90, 90, 90)
        draw = ImageDraw.Draw(canvas)
        draw.rectangle((0, y_base, total_w, y_base + row_h + (pad if ridx == 1 else 0)), fill=bg)
        draw.text(
            (pad, y_base + 10),
            f"NFUA OSD Wide MPRIS Media Card (200% HiDPI) - {mode.upper()} MODE  [Left: Python | Right: Rust]",
            fill=fg,
        )
        draw.text((pad, y_base + header_h), "Python (PyQt6)", fill=dim)
        draw.text((pad + card_w + 24, y_base + header_h), "Rust (x11rb + tiny-skia + zbus)", fill=dim)
        y_card = y_base + header_h + sub_h
        canvas.paste(py_shots[f"{mode}_media"], (pad, y_card))
        canvas.paste(rs_shots[f"{mode}_media"], (pad + card_w + 24, y_card))

    canvas.save(out_path)


def main():
    parser = argparse.ArgumentParser(description="A/B benchmark Python nfua-osd vs Rust nfua-osd-rs")
    parser.add_argument(
        "--python-osd",
        type=Path,
        default=REPO_ROOT.parent / "nfua-osd" / "run.py",
        help="Path to read-only Python nfua-osd run.py",
    )
    parser.add_argument(
        "--rust-bin",
        type=Path,
        default=REPO_ROOT / "target" / "release" / "nfua-osd-rs",
        help="Path to compiled Rust nfua-osd-rs release binary",
    )
    args = parser.parse_args()

    if not args.python_osd.is_file():
        raise SystemExit(f"Python reference not found: {args.python_osd}")
    if not args.rust_bin.is_file():
        raise SystemExit(f"Rust release binary not found: {args.rust_bin}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp_root = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-bench-"))
    try:
        stub_wpctl, stub_pactl, stub_state = create_audio_stubs(tmp_root / "stubs")
        with HiddenDisplay() as disp:
            py_res, py_shots = benchmark_candidate(
                "python",
                [sys.executable, str(args.python_osd), "--daemon"],
                disp.display,
                tmp_root,
                stub_wpctl,
                stub_pactl,
                stub_state,
            )
            rs_res, rs_shots = benchmark_candidate(
                "rust",
                [str(args.rust_bin), "--daemon"],
                disp.display,
                tmp_root,
                stub_wpctl,
                stub_pactl,
                stub_state,
            )

        # Binary / source footprint
        py_src_bytes = sum(
            p.stat().st_size for p in args.python_osd.parent.glob("*.py")
        )
        rs_bin_bytes = args.rust_bin.stat().st_size

        # Compose comparison sheets and calculate pixel diffs
        compose_comparison_sheet(py_shots, rs_shots, "dark", OUT_DIR / "compare_dark.png")
        compose_comparison_sheet(py_shots, rs_shots, "light", OUT_DIR / "compare_light.png")
        compose_media_comparison(py_shots, rs_shots, OUT_DIR / "compare_media.png")

        # Stack dark + light into one combined sheet
        img_d = Image.open(OUT_DIR / "compare_dark.png")
        img_l = Image.open(OUT_DIR / "compare_light.png")
        combined = Image.new("RGB", (max(img_d.width, img_l.width), img_d.height + img_l.height))
        combined.paste(img_d, (0, 0))
        combined.paste(img_l, (0, img_d.height))
        combined.save(OUT_DIR / "compare_all.png")

        visual_diffs = {}
        for k in py_shots:
            visual_diffs[k] = mean_abs_diff(py_shots[k], rs_shots[k])

        summary = {
            "python_source_bytes": py_src_bytes,
            "rust_release_binary_bytes": rs_bin_bytes,
            "python": py_res,
            "rust": rs_res,
            "visual_mean_abs_channel_diff": visual_diffs,
        }
        (OUT_DIR / "results.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, indent=2))
    finally:
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    main()
