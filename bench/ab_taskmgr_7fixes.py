#!/usr/bin/env python3
"""200% HiDPI side-by-side 1:1 proof capture for the 7 Task Manager parity fixes:
C++/Qt6 `nfua-taskmgr` (left) vs Rust `nfua-taskmgr-rs` (right) on private Xvfb :170..:179.

Strictly isolated HOME, XDG_CONFIG_HOME, XDG_CACHE_HOME, XDG_DATA_HOME, XDG_RUNTIME_DIR,
QT_NO_XDG_DESKTOP_PORTAL=1, prlimit --core=1:1. Never touches :0 or live user configs.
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
RUST_BIN = ROOT / "target/release/nfua-taskmgr-rs"
OUT_DIR = ROOT / "bench/out/taskmgr_7fixes"


def find_cpp_bin() -> Path:
    found = shutil.which("nfua-taskmgr")
    if found:
        return Path(found)
    fallback = Path.home() / ".local/bin/nfua-taskmgr"
    if fallback.exists():
        return fallback
    raise SystemExit("C++ nfua-taskmgr binary not found")


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(170, 180):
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
    raise RuntimeError("No free Xvfb display in :170..:179")


def make_env(display: str, tmp: Path, theme: str = "light") -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    cache = home / ".cache"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/taskmgr").mkdir(parents=True, exist_ok=True)
    (cache / "nfua/taskmgr").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)

    # Read-only copy of cached DMI memory info (zero sudo, identical hardware readout for both!)
    real_dmi = Path.home() / ".cache/nfua/taskmgr/dmi-memory.txt"
    if real_dmi.is_file():
        shutil.copy2(real_dmi, cache / "nfua/taskmgr/dmi-memory.txt")

    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/taskmgr/config.json").write_text(
        json.dumps({"themeMode": theme, "keepRunning": True})
    )
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(cache),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCALE_FACTOR": "2",
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_TASKMGR_TEST": "1",
        "NFUA_TASKMGR_NO_SUDO": "1",
        "NFUA_TASKMGR_AUTOMATION": "1",
        "NFUA_TASKMGR_NO_KILL": "1",
    }


def ask_sock(sock_path: Path, line: str) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(4.0)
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
    canvas = Image.new("RGB", (total_w, total_h), (24, 26, 30))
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

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-7fixes-"))
    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        # ------------------------------------------------------------------
        # 1. Capture Rust `nfua-taskmgr-rs` (Light Mode, 200% HiDPI)
        # ------------------------------------------------------------------
        env_rs = make_env(disp, tmp / "rs", "light")
        sock = Path(env_rs["XDG_RUNTIME_DIR"]) / "tm-7fixes.sock"
        env_rs["NFUA_TASKMGR_SOCKET"] = str(sock)

        rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--tab", "performance"],
            env=env_rs,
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
        # Let 3 samples accumulate so graphs have live curves!
        time.sleep(2.6)

        # Memory tab
        ask_sock(sock, "PERF memory")
        time.sleep(0.25)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_memory.png'}")
        ask_sock(sock, "PING")

        # Disk 0 tab (with Active time + Disk transfer rate graphs!)
        ask_sock(sock, "PERF disk0")
        time.sleep(0.25)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_disk.png'}")
        ask_sock(sock, "PING")

        # GPU 0 tab (switch slot 1 to GPU Temperature to prove interactive slot control!)
        ask_sock(sock, "PERF gpu")
        time.sleep(0.25)
        ask_sock(sock, "GPU_SLOT 1 temp")
        time.sleep(0.25)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_gpu.png'}")
        ask_sock(sock, "PING")

        # Summary View (compact size + highlight breathing room!)
        ask_sock(sock, "PERF memory")
        time.sleep(0.2)
        ask_sock(sock, "SUMMARY 1")
        time.sleep(0.25)
        st_rs_sum = json.loads(ask_sock(sock, "STATUS"))
        ask_sock(sock, f"SHOT {raw_dir / 'rs_summary.png'}")
        ask_sock(sock, "PING")
        ask_sock(sock, "SUMMARY 0")
        time.sleep(0.2)

        # Set Affinity & Properties dialogs for self PID
        my_pid = int(st_rs_sum["pid"])
        ask_sock(sock, f"SHOT_AFFINITY {my_pid} {raw_dir / 'rs_affinity.png'}")
        ask_sock(sock, "PING")
        ask_sock(sock, f"SHOT_PROPERTIES {my_pid} {raw_dir / 'rs_properties.png'}")
        ask_sock(sock, "PING")

        ask_sock(sock, "QUIT")
        reap(rs)

        # ------------------------------------------------------------------
        # 2. Capture C++/Qt6 `nfua-taskmgr` (Light Mode, 200% HiDPI)
        # ------------------------------------------------------------------
        env_cpp = make_env(disp, tmp / "cpp", "light")
        cpp = subprocess.Popen(
            ["prlimit", "--core=1:1", str(cpp_bin)],
            env=env_cpp,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(cpp)
        time.sleep(2.6)

        def cpp_test(cmd: str) -> str:
            r = subprocess.run(
                [str(cpp_bin), "--test", cmd],
                env=env_cpp,
                capture_output=True,
                text=True,
                check=False,
            )
            return r.stdout

        cpp_test("tab performance")
        time.sleep(0.8)

        # Memory tab
        cpp_test("tabcmd select mem")
        time.sleep(0.4)
        cpp_test(f"screenshot {raw_dir / 'cpp_memory.png'}")

        # Disk 0 tab (find first disk id from C++ dump or try disk:nvme0n1)
        st_cpp = cpp_test("dump")
        disk_id = "disk:nvme0n1"
        try:
            d_obj = json.loads(st_cpp)
            for dev in d_obj.get("devices", []):
                if str(dev.get("id", "")).startswith("disk:"):
                    disk_id = dev["id"]
                    break
        except Exception:
            pass
        cpp_test(f"tabcmd select {disk_id}")
        time.sleep(0.4)
        cpp_test(f"screenshot {raw_dir / 'cpp_disk.png'}")

        # GPU 0 tab (switch slot 1 to temp too for exact 1:1 visual comparison!)
        r_gpu = cpp_test("tabcmd select gpu")
        if '"ok":true' not in r_gpu:
            cpp_test("tabcmd select gpu:0")
        time.sleep(0.3)
        cpp_test("tabcmd gpuslot 1 temp")
        time.sleep(0.4)
        cpp_test(f"screenshot {raw_dir / 'cpp_gpu.png'}")

        # Summary View
        cpp_test("tabcmd select mem")
        time.sleep(0.2)
        cpp_test("tabcmd summary 1")
        time.sleep(0.4)
        cpp_test(f"screenshot {raw_dir / 'cpp_summary.png'}")

        subprocess.run(
            [str(cpp_bin), "--quit"],
            env=env_cpp,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        reap(cpp)

        # ------------------------------------------------------------------
        # 3. Compose all 5 200% HiDPI Side-by-Side Proof PNGs!
        # ------------------------------------------------------------------
        compose_side_by_side(
            raw_dir / "cpp_memory.png",
            raw_dir / "rs_memory.png",
            OUT_DIR / "compare_memory.png",
            "C++/Qt6 Performance > Memory (200% HiDPI)",
            "Rust nfua-taskmgr-rs > Memory 1:1 (200% HiDPI)",
        )
        compose_side_by_side(
            raw_dir / "cpp_disk.png",
            raw_dir / "rs_disk.png",
            OUT_DIR / "compare_disk.png",
            "C++/Qt6 Performance > Disk 0 (200% HiDPI)",
            "Rust nfua-taskmgr-rs > Disk 0 (2 Graphs + Stats)",
        )
        compose_side_by_side(
            raw_dir / "cpp_gpu.png",
            raw_dir / "rs_gpu.png",
            OUT_DIR / "compare_gpu.png",
            "C++/Qt6 Performance > GPU 0 (Slot 1 = Temp)",
            "Rust nfua-taskmgr-rs > GPU 0 (Interactive Slots, Slot 1 = Temp)",
        )
        compose_side_by_side(
            raw_dir / "cpp_summary.png",
            raw_dir / "rs_summary.png",
            OUT_DIR / "compare_summary.png",
            "C++/Qt6 Summary View",
            f"Rust Summary ({st_rs_sum['win_w']}x{st_rs_sum['win_h']})",
        )
        compose_side_by_side(
            raw_dir / "rs_affinity.png",
            raw_dir / "rs_properties.png",
            OUT_DIR / "compare_affinity_props.png",
            "Rust Processor Affinity Modal (200% HiDPI)",
            "Rust Process Properties Modal (General + Environment)",
        )
        print("OK: Generated all 5 proof PNGs in", OUT_DIR)
    finally:
        for p in procs:
            reap(p)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
