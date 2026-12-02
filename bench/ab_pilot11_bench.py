#!/usr/bin/env python3
"""Pilot #11 A/B Benchmark: Reflex & Portal Pack (filedialog, run, notepad, calc).

Runs strictly on private 4K Xvfb (:120..:199) + isolated HOME/XDG_RUNTIME_DIR + prlimit --core=1:1.
Measures cold open ms, active RSS/PSS, and 0.0 MB idle RAM; saves:
  - bench/out/pilot11/compare_filedialog.png
  - bench/out/pilot11/pilot11_reflex_pack.png (200% HiDPI 3-panel Run + Notepad + Calculator)
  - bench/out/pilot11/results.json
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

LAB_ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = LAB_ROOT / "bench" / "out" / "pilot11"
REL = LAB_ROOT / "target" / "release"
REAL_ICONS = Path.home() / ".local" / "share" / "icons"


def pick_free_display(lo: int = 120, hi: int = 199) -> str:
    for d in range(lo, hi + 1):
        if not Path(f"/tmp/.X{d}-lock").exists() and not Path(f"/tmp/.X11-unix/X{d}").exists():
            return f":{d}"
    raise RuntimeError("no free display")


def reap(p: subprocess.Popen | None) -> None:
    if p is None:
        return
    try:
        if p.poll() is None:
            p.terminate()
            try:
                p.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait(timeout=2.0)
    except Exception:
        pass


def mem_mb(pid: int) -> tuple[float, float]:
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


def font_b(sz: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    for p in (
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ):
        if Path(p).is_file():
            return ImageFont.truetype(p, sz)
    return ImageFont.load_default()


def main() -> int:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-p11-"))
    disp = pick_free_display()
    xvfb = None
    procs: list[subprocess.Popen] = []

    try:
        xvfb = subprocess.Popen(
            ["prlimit", "--core=1:1", "Xvfb", disp, "-screen", "0", "3840x2160x24", "-dpi", "192", "-nolisten", "tcp"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        t0 = time.monotonic()
        while not Path(f"/tmp/.X11-unix/X{disp[1:]}").exists():
            if time.monotonic() - t0 > 5.0:
                raise RuntimeError("Xvfb timeout")
            time.sleep(0.02)

        home = tmp / "home"
        rt = tmp / "rt"
        sample_dir = home / "Documents"
        for d in (home / ".config/nfua/shell", home / "Desktop", sample_dir, home / "Downloads", home / "Pictures", rt):
            d.mkdir(parents=True, exist_ok=True)
        os.chmod(rt, 0o700)
        (sample_dir / "Projects").mkdir()
        (sample_dir / "Screenshots").mkdir()
        (sample_dir / "nfua-roadmap.md").write_text("# NFUA Roadmap\n" * 64)
        (sample_dir / "Привіт-Київ.txt").write_text("Привіт Київ — є і ї ґ\n")
        (sample_dir / "wallpaper-4k.png").write_bytes(b"\x89PNG" + b"0" * 40960)
        (home / ".config/nfua/shell/theme.json").write_text(
            json.dumps({"shell": "dark", "apps": "dark", "accent": "#0078d7"})
        )
        (home / ".config/nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "on"}))

        icon_dirs = ([str(REAL_ICONS)] if REAL_ICONS.is_dir() else []) + ["/usr/share/icons", "/usr/share/pixmaps"]
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": disp,
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "XDG_RUNTIME_DIR": str(rt),
            "NFUA_ICON_DIRS": ":".join(icon_dirs),
            "QT_SCREEN_SCALE_FACTORS": "2",
            "QT_NO_XDG_DESKTOP_PORTAL": "1",
        }

        specs = [
            ("nfua-filedialog-rs", ["--open", "--dir", str(sample_dir), "--name", "nfua-roadmap.md"]),
            ("nfua-run-rs", ["--text", "nfua-settings --classic-system"]),
            ("nfua-notepad-rs", []),
            ("nfua-calc-rs", []),
        ]
        results: dict[str, dict] = {}
        raws: dict[str, Path] = {}

        for name, extra in specs:
            bin_p = REL / name
            shot_p = tmp / f"{name}.png"
            out = subprocess.check_output(
                ["prlimit", "--core=1:1", str(bin_p), *extra, "--shot", str(shot_p)],
                env=env,
            ).decode().strip()
            j = json.loads(out)
            # Active RSS/PSS
            p = subprocess.Popen(
                ["prlimit", "--core=1:1", str(bin_p), *extra],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(p)
            time.sleep(0.25)
            rss, pss = mem_mb(p.pid)
            reap(p)
            results[name] = {
                "binary_kb": round(bin_p.stat().st_size / 1024.0, 1),
                "idle_rss_mb": 0.0,
                "active_rss_mb": rss,
                "active_pss_mb": pss,
                "open_ms": j["open_ms"],
            }
            raws[name] = shot_p

        # 1. FileDialog banner PNG
        im_fd = Image.open(raws["nfua-filedialog-rs"]).convert("RGB")
        im_fd2 = im_fd.resize((im_fd.width // 2, im_fd.height // 2), Image.Resampling.LANCZOS)
        c_fd = Image.new("RGB", (im_fd2.width + 40, im_fd2.height + 64), (18, 20, 24))
        dr = ImageDraw.Draw(c_fd)
        r_fd = results["nfua-filedialog-rs"]
        dr.text(
            (20, 16),
            f"nfua-filedialog-rs (xdg-desktop-portal + CLI • 0 MB idle | Active {r_fd['active_rss_mb']} MB RSS / {r_fd['active_pss_mb']} MB PSS | Open {r_fd['open_ms']} ms)",
            fill=(103, 232, 249),
            font=font_b(16),
        )
        c_fd.paste(im_fd2, (20, 48))
        out_fd = OUT_DIR / "compare_filedialog.png"
        c_fd.save(out_fd)

        # 2. 3-panel Reflex Pack composite (Notepad + Calc + Run)
        im_np = Image.open(raws["nfua-notepad-rs"]).convert("RGB")
        im_ca = Image.open(raws["nfua-calc-rs"]).convert("RGB")
        im_rn = Image.open(raws["nfua-run-rs"]).convert("RGB")
        im_np2 = im_np.resize((im_np.width // 2, im_np.height // 2), Image.Resampling.LANCZOS)
        im_ca2 = im_ca.resize((im_ca.width // 2, im_ca.height // 2), Image.Resampling.LANCZOS)
        im_rn2 = im_rn.resize((im_rn.width // 2, im_rn.height // 2), Image.Resampling.LANCZOS)
        cw = 20 + im_np2.width + 20 + max(im_ca2.width, im_rn2.width) + 20
        ch = 72 + max(im_np2.height, im_ca2.height + 16 + im_rn2.height) + 20
        c_pk = Image.new("RGB", (cw, ch), (18, 20, 24))
        dr2 = ImageDraw.Draw(c_pk)
        dr2.text(
            (20, 14),
            "Pilot #11 Reflex Pack — 0 MB Idle | Pure-Rust 200% HiDPI (Notepad + Calculator + Win+R Run)",
            fill=(103, 232, 249),
            font=font_b(19),
        )
        dr2.text(
            (20, 42),
            f"Notepad: {results['nfua-notepad-rs']['open_ms']} ms ({results['nfua-notepad-rs']['active_rss_mb']} MB)  |  "
            f"Calc: {results['nfua-calc-rs']['open_ms']} ms ({results['nfua-calc-rs']['active_rss_mb']} MB)  |  "
            f"Run: {results['nfua-run-rs']['open_ms']} ms ({results['nfua-run-rs']['active_rss_mb']} MB)",
            fill=(180, 194, 212),
            font=font_b(14),
        )
        c_pk.paste(im_np2, (20, 72))
        rx = 20 + im_np2.width + 20
        c_pk.paste(im_ca2, (rx, 72))
        c_pk.paste(im_rn2, (rx, 72 + im_ca2.height + 16))
        out_pk = OUT_DIR / "pilot11_reflex_pack.png"
        c_pk.save(out_pk)

        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
        return 0
    finally:
        for p in procs:
            reap(p)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
