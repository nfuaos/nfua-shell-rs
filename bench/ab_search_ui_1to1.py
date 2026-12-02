#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + wake-to-paint benchmark:
Python/PyQt6 `nfua-search` flyout (left) vs Rust `nfua-search-ui-rs` (right)
at 200% HiDPI (3840x2160, QT_SCREEN_SCALE_FACTORS=2).

Strictly isolated on private Xvfb display :295..:299 with prlimit --core=1:1.
Never touches :0 or live user configs.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import tempfile
import threading
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-search-ui-rs"
PY_SRC = ROOT.parent / "nfua-search"
PY_FLYOUT = PY_SRC / "flyout.py"
OUT_DIR = ROOT / "bench/out/search_ui_1to1"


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
    for d in range(295, 300):
        if Path(f"/tmp/.X{d}-lock").exists() or Path(f"/tmp/.X11-unix/X{d}").exists():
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
        p.terminate()
        try:
            p.wait(timeout=2.0)
        except Exception:
            p.kill()
            p.wait()
    raise RuntimeError("No free Xvfb display in :295..:299")


def reap(proc: subprocess.Popen | None) -> None:
    if proc is None:
        return
    if proc.poll() is None:
        try:
            proc.terminate()
            proc.wait(timeout=2.5)
        except Exception:
            try:
                proc.kill()
                proc.wait(timeout=1.0)
            except Exception:
                pass


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode("utf-8"))
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(65536)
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
                r = ask_sock(sock_path, "PING", timeout=0.5)
                if r == "PONG" or r.startswith("OK"):
                    return
            except OSError:
                pass
        time.sleep(0.02)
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
    hdr = 54
    total_w = l_im.width + r_im.width + pad * 3
    total_h = target_h + hdr + pad * 2
    canvas = Image.new("RGB", (total_w, total_h), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 22)
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 15), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + l_im.width, 15), right_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(l_im, (pad, hdr))
    canvas.paste(r_im, (pad * 2 + l_im.width, hdr))
    canvas.save(out_path)


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * p))))
    return round(s[idx], 2)


class MockSearchd:
    """Identical deterministic searchd backend for both Python and Rust flyouts."""

    def __init__(self, sock_path: Path, docs_dir: Path, f1: Path, f2: Path) -> None:
        self.sock_path = sock_path
        self.stop_ev = threading.Event()
        self.srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.srv.bind(str(sock_path))
        self.srv.listen(16)
        self.srv.settimeout(0.2)
        self.apps = [
            {
                "type": "app",
                "key": "app:nfua-explorer",
                "name": "File Explorer",
                "icon": "system-file-manager",
                "argv": ["nfua-explorer"],
                "desktop": "/usr/share/applications/nfua-explorer.desktop",
            },
            {
                "type": "app",
                "key": "app:nfua-settings",
                "name": "Settings",
                "icon": "preferences-system",
                "argv": ["nfua-settings"],
                "desktop": "/usr/share/applications/nfua-settings.desktop",
            },
            {
                "type": "app",
                "key": "app:nfua-calc",
                "name": "Calculator",
                "icon": "accessories-calculator",
                "argv": ["nfua-calc"],
                "desktop": "/usr/share/applications/nfua-calc.desktop",
            },
            {
                "type": "app",
                "key": "app:nfua-notepad",
                "name": "Notepad",
                "icon": "accessories-text-editor",
                "argv": ["nfua-notepad"],
                "desktop": "/usr/share/applications/nfua-notepad.desktop",
            },
        ]
        self.recent = [
            {
                "type": "file",
                "key": f"file:{f1}",
                "name": "Project Plan.txt",
                "path": str(f1),
                "dir": str(docs_dir),
                "kind": "doc",
                "cat": "documents",
                "size": 45,
                "mtime": 1796169600,
                "match": "name",
                "content": True,
            },
            {
                "type": "file",
                "key": f"file:{f2}",
                "name": "Quarterly Report.md",
                "path": str(f2),
                "dir": str(docs_dir),
                "kind": "doc",
                "cat": "documents",
                "size": 1240,
                "mtime": 1796083200,
                "match": "name",
            },
        ]
        self.thread = threading.Thread(target=self._accept_loop, daemon=True)
        self.thread.start()

    def _accept_loop(self) -> None:
        while not self.stop_ev.is_set():
            try:
                conn, _ = self.srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(target=self._serve_conn, args=(conn,), daemon=True).start()

    def _serve_conn(self, conn: socket.socket) -> None:
        buf = b""
        while not self.stop_ev.is_set():
            try:
                chunk = conn.recv(65536)
            except OSError:
                break
            if not chunk:
                break
            buf += chunk
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                if not line.strip():
                    continue
                req = json.loads(line)
                op = req.get("op")
                rid = req.get("id")
                if op == "home":
                    out = {
                        "id": rid,
                        "ok": True,
                        "apps": self.apps,
                        "recent": self.recent,
                        "searches": ["display settings", "project plan", "240*16"],
                    }
                elif op == "status":
                    out = {
                        "id": rid,
                        "ok": True,
                        "indexer": {"state": "idle", "entries": 14820, "manual_pause": False},
                        "stats": {"entries": 14820},
                    }
                elif op == "search":
                    q = req.get("q", "")
                    best = self.recent[0]
                    out = {
                        "id": rid,
                        "ok": True,
                        "q": q,
                        "cat": "all",
                        "best": best,
                        "groups": [
                            {"cat": "apps", "title": "Apps", "items": [self.apps[1], self.apps[3]], "more": 0},
                            {"cat": "documents", "title": "Documents", "items": [self.recent[1]], "more": 3},
                            {
                                "cat": "settings",
                                "title": "Settings",
                                "items": [
                                    {
                                        "type": "setting",
                                        "key": "setting:display",
                                        "name": "Display settings",
                                        "icon": "preferences-desktop-display",
                                        "argv": ["nfua-settings", "--page", "display"],
                                    }
                                ],
                                "more": 0,
                            },
                            {
                                "cat": "web",
                                "title": "Search the web",
                                "items": [
                                    {
                                        "type": "web",
                                        "key": f"web:{q}",
                                        "name": q,
                                        "sub": "See web results",
                                        "url": f"https://www.google.com/search?q={q}",
                                    }
                                ],
                                "more": 0,
                            },
                        ],
                        "items": [],
                        "took_ms": 0.4,
                        "state": "idle",
                    }
                elif op == "snippet":
                    out = {
                        "id": rid,
                        "ok": True,
                        "lines": ["NFUA OS 26.04 roadmap and release plan notes"],
                    }
                else:
                    out = {"id": rid, "ok": True}
                try:
                    conn.sendall((json.dumps(out) + "\n").encode("utf-8"))
                except OSError:
                    break
        conn.close()

    def close(self) -> None:
        self.stop_ev.set()
        try:
            self.srv.close()
        except OSError:
            pass


def make_env(
    display: str,
    home: Path,
    rt: Path,
    theme: str,
    fsock: Path,
    ssock: Path,
) -> dict[str, str]:
    cfg = home / ".config"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/search").mkdir(parents=True, exist_ok=True)
    (rt / "nfua/taskbar").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (rt / "nfua/taskbar/geometry.json").write_text(
        json.dumps(
            {
                "version": 1,
                "edge": "bottom",
                "scale": 2.0,
                "monitor": [0, 0, 3840, 2160],
                "rect": [0, 2080, 3840, 80],
                "parts": {"start": [0, 2080, 96, 80], "search": [96, 2080, 96, 80]},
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
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_SEARCH_DRYRUN": "1",
        "NFUA_SEARCH_UI_TEST": "1",
        "NFUA_SEARCH_FLYOUT_SOCKET": str(fsock),
        "NFUA_SEARCH_SOCKET": str(ssock),
        "NFUA_SEARCH_CONFIG_DIR": str(cfg / "nfua/search"),
        "NFUA_SEARCH_CACHE_DIR": str(home / ".cache/nfua/search"),
        "NFUA_SEARCH_DATA_DIR": str(home / ".local/share/nfua/search"),
        "NFUA_SEARCH_RUNTIME_DIR": str(rt),
        "NFUA_TASKBAR_GEOMETRY_FILE": str(rt / "nfua/taskbar/geometry.json"),
    }


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_FLYOUT.exists():
        raise SystemExit(f"Python reference not found: {PY_FLYOUT}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-search-ui-"))
    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []
    mock_sd: MockSearchd | None = None

    try:
        shared_home = tmp / "home"
        docs = shared_home / "Documents"
        docs.mkdir(parents=True, exist_ok=True)
        f1 = docs / "Project Plan.txt"
        f1.write_text("NFUA OS 26.04 roadmap and release plan notes\n")
        f2 = docs / "Quarterly Report.md"
        f2.write_text("# Quarterly Report\n")

        shared_rt = tmp / "rt"
        shared_rt.mkdir(parents=True, exist_ok=True)
        ssock = shared_rt / "searchd.sock"
        mock_sd = MockSearchd(ssock, docs, f1, f2)

        # ------------------------------------------------------------------
        # 1. Cold-start latency (5 runs Rust, 3 runs Python)
        # ------------------------------------------------------------------
        rs_cold_runs: list[float] = []
        for idx in range(5):
            rt_i = tmp / f"rt_rs_cold_{idx}"
            rt_i.mkdir(parents=True, exist_ok=True)
            fsock = rt_i / "flyout.sock"
            env_c = make_env(disp, shared_home, rt_i, "dark", fsock, ssock)
            shot_p = tmp / f"rs_cold_{idx}.png"
            t0 = time.perf_counter()
            subprocess.run(
                [
                    "prlimit",
                    "--core=1:1",
                    str(RUST_BIN),
                    "--standalone",
                    "--dry-run",
                    "--shot",
                    str(shot_p),
                ],
                env=env_c,
                capture_output=True,
                text=True,
                check=True,
            )
            rs_cold_runs.append(round((time.perf_counter() - t0) * 1000.0, 2))

        py_cold_runs: list[float] = []
        for idx in range(3):
            rt_i = tmp / f"rt_py_cold_{idx}"
            rt_i.mkdir(parents=True, exist_ok=True)
            fsock = rt_i / "flyout.sock"
            env_c = make_env(disp, shared_home, rt_i, "dark", fsock, ssock)
            t0 = time.perf_counter()
            p = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_FLYOUT), "--show"],
                env=env_c,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(p)
            wait_sock(fsock)
            dl = time.monotonic() + 4.0
            while time.monotonic() < dl:
                st = json.loads(ask_sock(fsock, "STATS")[3:])
                if st.get("visible"):
                    break
                time.sleep(0.01)
            py_cold_runs.append(round((time.perf_counter() - t0) * 1000.0, 2))
            ask_sock(fsock, "QUIT")
            reap(p)

        # ------------------------------------------------------------------
        # 2. Rust Daemon: Hidden RSS/PSS, Active RSS/PSS/Peak, Wake Latency, Shots
        # ------------------------------------------------------------------
        rt_rs = tmp / "rt_rs_live"
        rt_rs.mkdir(parents=True, exist_ok=True)
        fsock_rs = rt_rs / "flyout.sock"
        env_rs = make_env(disp, shared_home, rt_rs, "dark", fsock_rs, ssock)
        rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"],
            env=env_rs,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(rs)
        wait_sock(fsock_rs)
        time.sleep(0.25)
        rs_hid_rss, rs_hid_pss, _ = read_mem_mb(rs.pid)

        rs_wake_ms: list[float] = []
        rs_show_internal: list[float] = []
        for _ in range(15):
            ask_sock(fsock_rs, "HIDE")
            time.sleep(0.02)
            t0 = time.perf_counter()
            ask_sock(fsock_rs, "SHOW")
            rs_wake_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))
            st = json.loads(ask_sock(fsock_rs, "STATS")[3:])
            if st.get("show_ms") is not None:
                rs_show_internal.append(float(st["show_ms"]))

        # Dark Home shot
        ask_sock(fsock_rs, "HIDE")
        time.sleep(0.05)
        ask_sock(fsock_rs, "SHOW")
        time.sleep(0.25)
        rs_act_rss, rs_act_pss, rs_peak = read_mem_mb(rs.pid)
        ask_sock(fsock_rs, f"SHOT {raw_dir / 'rs_dark.png'}")

        # Dark Active Query Results + Preview Pane shot
        ask_sock(fsock_rs, "QUERY plan")
        time.sleep(0.25)
        ask_sock(fsock_rs, f"SHOT {raw_dir / 'rs_results.png'}")

        # Light Home shot
        ask_sock(fsock_rs, "THEME light")
        ask_sock(fsock_rs, "QUERY ")
        time.sleep(0.25)
        ask_sock(fsock_rs, f"SHOT {raw_dir / 'rs_light.png'}")

        # Verify hidden RSS after hiding (SHM dropped!)
        ask_sock(fsock_rs, "HIDE")
        time.sleep(0.15)
        rs_after_hide_rss, rs_after_hide_pss, _ = read_mem_mb(rs.pid)
        rs_hid_stats = json.loads(ask_sock(fsock_rs, "STATS")[3:])

        ask_sock(fsock_rs, "QUIT")
        reap(rs)

        # ------------------------------------------------------------------
        # 3. Python Daemon: Hidden RSS/PSS, Active RSS/PSS/Peak, Wake Latency, Shots
        # ------------------------------------------------------------------
        rt_py = tmp / "rt_py_live"
        rt_py.mkdir(parents=True, exist_ok=True)
        fsock_py = rt_py / "flyout.sock"
        env_py = make_env(disp, shared_home, rt_py, "dark", fsock_py, ssock)
        py = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(PY_FLYOUT)],
            env=env_py,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(py)
        wait_sock(fsock_py)
        time.sleep(0.45)
        py_hid_rss, py_hid_pss, _ = read_mem_mb(py.pid)

        py_wake_ms: list[float] = []
        py_show_internal: list[float] = []
        for _ in range(15):
            ask_sock(fsock_py, "HIDE")
            time.sleep(0.03)
            t0 = time.perf_counter()
            ask_sock(fsock_py, "SHOW")
            py_wake_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))
            st = json.loads(ask_sock(fsock_py, "STATS")[3:])
            if st.get("show_ms") is not None:
                py_show_internal.append(float(st["show_ms"]))

        # Dark Home shot
        ask_sock(fsock_py, "HIDE")
        time.sleep(0.08)
        ask_sock(fsock_py, "SHOW")
        time.sleep(0.35)
        py_act_rss, py_act_pss, py_peak = read_mem_mb(py.pid)
        grab_root_crop(disp, raw_dir / "py_dark.png")

        # Dark Active Query Results + Preview Pane shot
        ask_sock(fsock_py, "QUERY plan")
        time.sleep(0.4)
        grab_root_crop(disp, raw_dir / "py_results.png")

        # Switch to Light mode live & Home shot
        (shared_home / ".config/nfua/shell/theme.json").write_text(
            json.dumps({"shell": "light", "apps": "light", "accent": "#0078d7"})
        )
        time.sleep(0.35)
        ask_sock(fsock_py, "QUERY ")
        time.sleep(0.35)
        grab_root_crop(disp, raw_dir / "py_light.png")

        ask_sock(fsock_py, "HIDE")
        time.sleep(0.15)
        py_after_hide_rss, py_after_hide_pss, _ = read_mem_mb(py.pid)

        ask_sock(fsock_py, "QUIT")
        reap(py)

        # ------------------------------------------------------------------
        # 4. Compose Side-by-Side 200% HiDPI Proof PNGs
        # ------------------------------------------------------------------
        rs_cold_p50 = pct(rs_cold_runs, 0.50)
        py_cold_p50 = pct(py_cold_runs, 0.50)
        rs_wake_p50 = pct(rs_wake_ms, 0.50)
        py_wake_p50 = pct(py_wake_ms, 0.50)

        compose_side_by_side(
            raw_dir / "py_dark.png",
            raw_dir / "rs_dark.png",
            OUT_DIR / "compare_search_dark.png",
            f"Python/PyQt6 nfua-search (Dark Home — {py_hid_rss:.1f} MB hidden / {py_act_rss:.1f} MB active)",
            f"Rust nfua-search-ui-rs 1:1 (Dark Home — {rs_hid_rss:.1f} MB hidden / {rs_act_rss:.1f} MB active)",
        )
        compose_side_by_side(
            raw_dir / "py_light.png",
            raw_dir / "rs_light.png",
            OUT_DIR / "compare_search_light.png",
            f"Python/PyQt6 nfua-search (Light Home — {py_hid_rss:.1f} MB hidden)",
            f"Rust nfua-search-ui-rs 1:1 (Light Home — {rs_hid_rss:.1f} MB hidden)",
        )
        compose_side_by_side(
            raw_dir / "py_results.png",
            raw_dir / "rs_results.png",
            OUT_DIR / "compare_search_results.png",
            f"Python/PyQt6 nfua-search (Query 'plan' + Preview Pane, 200% HiDPI)",
            f"Rust nfua-search-ui-rs 1:1 (Query 'plan' + Preview Pane, 200% HiDPI)",
        )

        results = {
            "display": disp,
            "scale": "200% (3840x2160, QT_SCREEN_SCALE_FACTORS=2)",
            "python_reference": {
                "hidden_rss_mb": py_hid_rss,
                "hidden_pss_mb": py_hid_pss,
                "after_hide_rss_mb": py_after_hide_rss,
                "after_hide_pss_mb": py_after_hide_pss,
                "active_rss_mb": py_act_rss,
                "active_pss_mb": py_act_pss,
                "peak_rss_mb": py_peak,
                "cold_start_ms_runs": py_cold_runs,
                "cold_start_p50_ms": py_cold_p50,
                "cold_start_p95_ms": pct(py_cold_runs, 0.95),
                "wake_ipc_p50_ms": py_wake_p50,
                "wake_ipc_p95_ms": pct(py_wake_ms, 0.95),
                "show_internal_p50_ms": pct(py_show_internal, 0.50),
            },
            "rust_1to1": {
                "hidden_rss_mb": rs_hid_rss,
                "hidden_pss_mb": rs_hid_pss,
                "after_hide_rss_mb": rs_after_hide_rss,
                "after_hide_pss_mb": rs_after_hide_pss,
                "after_hide_shm_bytes": rs_hid_stats.get("shm_bytes"),
                "active_rss_mb": rs_act_rss,
                "active_pss_mb": rs_act_pss,
                "peak_rss_mb": rs_peak,
                "cold_start_ms_runs": rs_cold_runs,
                "cold_start_p50_ms": rs_cold_p50,
                "cold_start_p95_ms": pct(rs_cold_runs, 0.95),
                "wake_ipc_p50_ms": rs_wake_p50,
                "wake_ipc_p95_ms": pct(rs_wake_ms, 0.95),
                "show_internal_p50_ms": pct(rs_show_internal, 0.50),
                "binary_size_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
            },
            "speedup": {
                "hidden_rss_reduction_x": round(py_hid_rss / max(rs_hid_rss, 0.1), 2),
                "hidden_pss_reduction_x": round(py_hid_pss / max(rs_hid_pss, 0.1), 2),
                "active_rss_reduction_x": round(py_act_rss / max(rs_act_rss, 0.1), 2),
                "cold_start_speedup_x": round(py_cold_p50 / max(rs_cold_p50, 0.1), 2),
                "wake_speedup_x": round(py_wake_p50 / max(rs_wake_p50, 0.1), 2),
            },
            "screenshots": [
                str(OUT_DIR / "compare_search_dark.png"),
                str(OUT_DIR / "compare_search_light.png"),
                str(OUT_DIR / "compare_search_results.png"),
            ],
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        if mock_sd is not None:
            mock_sd.close()
        for p in reversed(procs):
            reap(p)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
