#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + wake-to-paint latency benchmark:
Python/PyQt6 `nfua-clipboard` (left) vs Rust `nfua-clipboard-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :250..:254 with prlimit --core=1:1.
Never touches :0 or live user configs.
"""

from __future__ import annotations

import hashlib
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
RUST_BIN = ROOT / "target/release/nfua-clipboard-rs"
PY_SRC = Path(os.environ.get("NFUA_CLIPBOARD_REF", str(ROOT.parent / "nfua-clipboard")))
PY_DAEMON = PY_SRC / "clipboard.py"
OUT_DIR = ROOT / "bench/out/clipboard_1to1"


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


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(250, 255):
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
                "-noreset",
                "-nolisten",
                "tcp",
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
            time.sleep(0.03)
        p.kill()
        p.wait()
    raise RuntimeError("No free Xvfb display in :250..:254")


def make_sample_png(tmp: Path, w: int = 480, h: int = 220) -> bytes:
    im = Image.new("RGBA", (w, h), (22, 34, 52, 255))
    dr = ImageDraw.Draw(im)
    for y in range(h):
        r = int(20 + 40 * (y / h))
        g = int(45 + 90 * (y / h))
        b = int(95 + 110 * (y / h))
        dr.line([(0, y), (w, y)], fill=(r, g, b, 255))
    dr.rectangle([28, 28, w - 28, h - 28], outline=(255, 214, 10, 255), width=4)
    dr.rectangle([60, 60, 140, 140], fill=(43, 157, 244, 255))
    dr.rectangle([160, 60, 240, 140], fill=(255, 214, 10, 255))
    dr.rectangle([260, 60, 420, 140], fill=(46, 204, 113, 255))
    p = tmp / "sample_thumb.png"
    im.save(p, "PNG")
    return p.read_bytes()


def seed_store(data_dir: Path, img_bytes: bytes) -> None:
    d = data_dir / "data"
    d.mkdir(parents=True, exist_ok=True)
    now = time.time()
    items = []

    id1 = "1111111111111111"
    (d / id1).mkdir(exist_ok=True)
    t1 = (
        "NFUA OS Clipboard History — pinned release notes\n"
        "Привіт Київ! Підтримка є і ї ґ на 200% HiDPI екрані.\n"
        "Line three wraps cleanly with exact typography and ellipsis when longer than three lines total."
    )
    (d / id1 / "f0").write_bytes(t1.encode("utf-8"))
    items.append(
        {
            "id": id1,
            "time": now - 10,
            "pinned": True,
            "kind": "text",
            "preview": t1,
            "formats": [["text/plain", "f0", len(t1.encode("utf-8"))]],
            "files": [],
            "cut": False,
            "w": 0,
            "h": 0,
            "key": hashlib.sha1(b"text" + t1.encode("utf-8")).hexdigest(),
            "size": len(t1.encode("utf-8")),
            "thumb": "",
            "file": "",
        }
    )

    id2 = "2222222222222222"
    (d / id2).mkdir(exist_ok=True)
    (d / id2 / "f0").write_bytes(img_bytes)
    (d / id2 / "thumb.png").write_bytes(img_bytes)
    items.append(
        {
            "id": id2,
            "time": now - 20,
            "pinned": False,
            "kind": "image",
            "preview": "480 x 220",
            "formats": [["image/png", "f0", len(img_bytes)]],
            "files": [],
            "cut": False,
            "w": 480,
            "h": 220,
            "key": hashlib.sha1(b"image" + img_bytes).hexdigest(),
            "size": len(img_bytes),
            "thumb": "thumb.png",
            "file": "",
        }
    )

    id3 = "3333333333333333"
    (d / id3).mkdir(exist_ok=True)
    uris = (
        "file:///tmp/report.pdf\n"
        "file:///tmp/notes.txt\n"
        "file:///tmp/archive.tar.gz\n"
        "file:///tmp/extra.png\n"
    )
    (d / id3 / "f0").write_bytes(uris.encode("utf-8"))
    items.append(
        {
            "id": id3,
            "time": now - 30,
            "pinned": False,
            "kind": "files",
            "preview": "report.pdf\nnotes.txt\narchive.tar.gz\nextra.png",
            "formats": [["text/uri-list", "f0", len(uris)]],
            "files": [
                "/tmp/report.pdf",
                "/tmp/notes.txt",
                "/tmp/archive.tar.gz",
                "/tmp/extra.png",
            ],
            "cut": False,
            "w": 0,
            "h": 0,
            "key": hashlib.sha1(b"files" + uris.encode("utf-8")).hexdigest(),
            "size": len(uris),
            "thumb": "",
            "file": "",
        }
    )

    id4 = "4444444444444444"
    (d / id4).mkdir(exist_ok=True)
    t4 = "cargo test --release -p nfua-clipboard-rs"
    (d / id4 / "f0").write_bytes(t4.encode("utf-8"))
    items.append(
        {
            "id": id4,
            "time": now - 40,
            "pinned": False,
            "kind": "text",
            "preview": t4,
            "formats": [["text/plain", "f0", len(t4)]],
            "files": [],
            "cut": False,
            "w": 0,
            "h": 0,
            "key": hashlib.sha1(b"text" + t4.encode("utf-8")).hexdigest(),
            "size": len(t4),
            "thumb": "",
            "file": "",
        }
    )

    id5 = "5555555555555555"
    (d / id5).mkdir(exist_ok=True)
    t5 = "Zero-flicker MIT-SHM backbuffer at 160 Hz with uncomposited X11."
    (d / id5 / "f0").write_bytes(t5.encode("utf-8"))
    items.append(
        {
            "id": id5,
            "time": now - 50,
            "pinned": False,
            "kind": "text",
            "preview": t5,
            "formats": [["text/plain", "f0", len(t5)]],
            "files": [],
            "cut": False,
            "w": 0,
            "h": 0,
            "key": hashlib.sha1(b"text" + t5.encode("utf-8")).hexdigest(),
            "size": len(t5),
            "thumb": "",
            "file": "",
        }
    )

    (data_dir / "index.json").write_text(json.dumps({"version": 1, "items": items}))


def make_env(display: str, sub: Path, mode: str, img_bytes: bytes) -> tuple[dict[str, str], Path]:
    home = sub / "home"
    cfg = home / ".config"
    data = home / ".local/share/nfua/clipboard"
    rt = sub / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/clipboard").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    os.chmod(rt, 0o700)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": mode, "apps": mode, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/clipboard/clipboard.json").write_text(json.dumps({"position": "screen"}))
    seed_store(data, img_bytes)
    sock = rt / f"clip-{mode}.sock"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCALE_FACTOR": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_CLIPBOARD_SERVER": str(sock),
        "NFUA_CLIPBOARD_NO_TRAY": "1",
        "NFUA_CLIPBOARD_NO_DBUS": "1",
        "NFUA_CLIPBOARD_TEST": "1",
    }
    return env, sock


def ask_sock(sock_path: Path, cmd: str) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(4.0)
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
    dl = time.monotonic() + 8.0
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING") in ("OK", "PONG"):
                    return
            except OSError:
                pass
        time.sleep(0.015)
    raise TimeoutError(f"Socket never became ready: {sock_path}")


def grab_root_crop(display: str, out_png: Path) -> None:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); pm = app.primaryScreen().grabWindow(0); pm.save(sys.argv[1])",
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
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 22)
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


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * p))))
    return round(s[idx], 2)


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_DAEMON.exists():
        raise SystemExit(f"Python reference not found: {PY_DAEMON}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-clip-"))
    disp, xvfb = start_xvfb()
    img_bytes = make_sample_png(tmp)

    try:
        # ------------------------------------------------------------------
        # 1. Cold-start (daemon ready to answer PING)
        # ------------------------------------------------------------------
        rs_cold: list[float] = []
        for idx in range(5):
            env_c, sock_c = make_env(disp, tmp / f"rs_cold_{idx}", "dark", img_bytes)
            t0 = time.perf_counter()
            p = subprocess.Popen(
                ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"],
                env=env_c,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                wait_sock(sock_c)
                rs_cold.append(round((time.perf_counter() - t0) * 1000.0, 2))
                ask_sock(sock_c, "QUIT")
                p.wait(timeout=2.0)
            finally:
                reap(p)

        py_cold: list[float] = []
        for idx in range(3):
            env_c, sock_c = make_env(disp, tmp / f"py_cold_{idx}", "dark", img_bytes)
            t0 = time.perf_counter()
            p = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_DAEMON)],
                env=env_c,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                wait_sock(sock_c)
                py_cold.append(round((time.perf_counter() - t0) * 1000.0, 2))
                ask_sock(sock_c, "QUIT")
                p.wait(timeout=3.0)
            finally:
                reap(p)

        # ------------------------------------------------------------------
        # 2. Dark & Light 200% HiDPI screenshots + Resident RSS/PSS + Wake Latency
        # ------------------------------------------------------------------
        rs_wake: list[float] = []
        py_wake: list[float] = []
        rs_mem_startup = (0.0, 0.0, 0.0)
        py_mem_startup = (0.0, 0.0, 0.0)
        rs_mem_idle = (0.0, 0.0, 0.0)
        py_mem_idle = (0.0, 0.0, 0.0)
        rs_shm_hidden = -1
        sizes: dict[str, list[int]] = {}

        for mode in ("dark", "light"):
            # --- Python ---
            env_py, sock_py = make_env(disp, tmp / f"py_{mode}", mode, img_bytes)
            p_py = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_DAEMON)],
                env=env_py,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                wait_sock(sock_py)
                if mode == "dark":
                    time.sleep(0.1)
                    py_mem_startup = read_mem_mb(p_py.pid)
                    for _ in range(10):
                        t0 = time.perf_counter()
                        ask_sock(sock_py, "SHOW")
                        time.sleep(0.04)
                        st = json.loads(ask_sock(sock_py, "STATS"))
                        oms = st.get("open_ms") or []
                        py_wake.append(
                            float(oms[-1]) if oms else round((time.perf_counter() - t0) * 1000.0, 2)
                        )
                        ask_sock(sock_py, "HIDE")
                        time.sleep(0.03)
                    time.sleep(0.2)
                    py_mem_idle = read_mem_mb(p_py.pid)

                ask_sock(sock_py, "SHOW")
                time.sleep(0.25)
                py_png = raw_dir / f"py_{mode}.png"
                grab_root_crop(disp, py_png)
                sizes[f"py_{mode}"] = list(Image.open(py_png).size)
                ask_sock(sock_py, "QUIT")
                p_py.wait(timeout=3.0)
            finally:
                reap(p_py)

            # --- Rust ---
            env_rs, sock_rs = make_env(disp, tmp / f"rs_{mode}", mode, img_bytes)
            p_rs = subprocess.Popen(
                ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"],
                env=env_rs,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                wait_sock(sock_rs)
                if mode == "dark":
                    time.sleep(0.1)
                    rs_mem_startup = read_mem_mb(p_rs.pid)
                    # Warm first show once, then measure 15 warm wake-to-paint cycles
                    ask_sock(sock_rs, "SHOW")
                    ask_sock(sock_rs, "HIDE")
                    for _ in range(15):
                        ask_sock(sock_rs, "SHOW")
                        st = json.loads(ask_sock(sock_rs, "STATS"))
                        oms = st.get("open_ms") or []
                        if oms:
                            rs_wake.append(float(oms[-1]))
                        ask_sock(sock_rs, "HIDE")
                    time.sleep(0.15)
                    st_idle = json.loads(ask_sock(sock_rs, "STATS"))
                    rs_shm_hidden = int(st_idle.get("shm_bytes", -1))
                    rs_mem_idle = read_mem_mb(p_rs.pid)

                ask_sock(sock_rs, "SHOW")
                time.sleep(0.15)
                rs_png = raw_dir / f"rs_{mode}.png"
                grab_root_crop(disp, rs_png)
                sizes[f"rs_{mode}"] = list(Image.open(rs_png).size)
                ask_sock(sock_rs, "QUIT")
                p_rs.wait(timeout=3.0)
            finally:
                reap(p_rs)

            compose_side_by_side(
                raw_dir / f"py_{mode}.png",
                raw_dir / f"rs_{mode}.png",
                OUT_DIR / f"compare_clipboard_{mode}.png",
                f"Python nfua-clipboard ({mode.title()}, 200%)",
                f"Rust nfua-clipboard-rs ({mode.title()}, 200%)",
            )

        results = {
            "pilot": "nfua-clipboard-rs",
            "scale": "200% (3840x2160)",
            "python": {
                "startup_idle_rss_mb": py_mem_startup[0],
                "startup_idle_pss_mb": py_mem_startup[1],
                "post_hide_rss_mb": py_mem_idle[0],
                "post_hide_pss_mb": py_mem_idle[1],
                "peak_rss_mb": py_mem_idle[2],
                "cold_start_ms_p50": pct(py_cold, 0.5),
                "cold_start_runs_ms": py_cold,
                "wake_to_paint_ms_p50": pct(py_wake, 0.5),
                "wake_to_paint_ms_p95": pct(py_wake, 0.95),
            },
            "rust": {
                "startup_idle_rss_mb": rs_mem_startup[0],
                "startup_idle_pss_mb": rs_mem_startup[1],
                "post_hide_rss_mb": rs_mem_idle[0],
                "post_hide_pss_mb": rs_mem_idle[1],
                "peak_rss_mb": rs_mem_idle[2],
                "shm_bytes_hidden": rs_shm_hidden,
                "cold_start_ms_p50": pct(rs_cold, 0.5),
                "cold_start_runs_ms": rs_cold,
                "wake_to_paint_ms_p50": pct(rs_wake, 0.5),
                "wake_to_paint_ms_p95": pct(rs_wake, 0.95),
                "binary_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
            },
            "ratios": {
                "startup_rss_reduction_x": round(
                    py_mem_startup[0] / max(rs_mem_startup[0], 0.01), 2
                ),
                "startup_pss_reduction_x": round(
                    py_mem_startup[1] / max(rs_mem_startup[1], 0.01), 2
                ),
                "post_hide_rss_reduction_x": round(
                    py_mem_idle[0] / max(rs_mem_idle[0], 0.01), 2
                ),
                "post_hide_pss_reduction_x": round(
                    py_mem_idle[1] / max(rs_mem_idle[1], 0.01), 2
                ),
                "cold_speedup_x": round(pct(py_cold, 0.5) / max(pct(rs_cold, 0.5), 0.01), 2),
            },
            "screenshot_sizes": sizes,
            "proofs": {
                "dark": str(OUT_DIR / "compare_clipboard_dark.png"),
                "light": str(OUT_DIR / "compare_clipboard_light.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
