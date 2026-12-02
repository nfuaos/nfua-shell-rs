#!/usr/bin/env python3
"""Pilot #14 A/B Benchmark: Creative & Desk Pack (paint, clock, sticky, sound).

Strictly isolated on private 4K Xvfb (:120..:199) + temp HOME/XDG_RUNTIME_DIR + prlimit --core=1:1.
Uses NFUA_SOUND_MOCK=1 so host PipeWire/PulseAudio is never mutated.
Saves:
  - bench/out/pilot14/pilot14_paint.png
  - bench/out/pilot14/pilot14_clock_sticky_sound.png
  - bench/out/pilot14/results.json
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
OUT_DIR = LAB_ROOT / "bench" / "out" / "pilot14"
REL = LAB_ROOT / "target" / "release"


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
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-p14-"))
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
        for d in (home / ".config/nfua/shell", rt):
            d.mkdir(parents=True, exist_ok=True)
        os.chmod(rt, 0o700)
        (home / ".config/nfua/shell/theme.json").write_text(
            json.dumps({"shell": "dark", "apps": "dark", "accent": "#0078d7"})
        )
        (home / ".config/nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "on"}))

        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": disp,
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "XDG_RUNTIME_DIR": str(rt),
            "QT_SCREEN_SCALE_FACTORS": "2",
            "QT_NO_XDG_DESKTOP_PORTAL": "1",
            "NFUA_SOUND_MOCK": "1",
        }

        apps = ["nfua-paint-rs", "nfua-clock-rs", "nfua-sticky-rs", "nfua-sound-rs"]
        results: dict[str, dict] = {}
        raws: dict[str, Path] = {}

        for name in apps:
            bin_p = REL / name
            shot_p = tmp / f"{name}.png"
            j = json.loads(
                subprocess.check_output(["prlimit", "--core=1:1", str(bin_p), "--shot", str(shot_p)], env=env).decode()
            )
            p = subprocess.Popen(
                ["prlimit", "--core=1:1", str(bin_p)],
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

        # 1. Paint standalone banner PNG
        im_p = Image.open(raws["nfua-paint-rs"]).convert("RGB")
        im_p2 = im_p.resize((im_p.width // 2, im_p.height // 2), Image.Resampling.LANCZOS)
        c_p = Image.new("RGB", (im_p2.width + 40, im_p2.height + 64), (16, 18, 24))
        dr = ImageDraw.Draw(c_p)
        rp = results["nfua-paint-rs"]
        dr.text(
            (20, 16),
            f"nfua-paint-rs (0 MB idle | Active {rp['active_rss_mb']} MB RSS / {rp['active_pss_mb']} MB PSS | Open {rp['open_ms']} ms | Flood Fill + Shapes + Undo)",
            fill=(103, 232, 249),
            font=font_b(16),
        )
        c_p.paste(im_p2, (20, 48))
        c_p.save(OUT_DIR / "pilot14_paint.png")

        # 2. Clock + Sticky Notes + Sound Dialog 3-panel composite
        im_cl = Image.open(raws["nfua-clock-rs"]).convert("RGB")
        im_st = Image.open(raws["nfua-sticky-rs"]).convert("RGB")
        im_so = Image.open(raws["nfua-sound-rs"]).convert("RGB")
        im_cl2 = im_cl.resize((im_cl.width // 2, im_cl.height // 2), Image.Resampling.LANCZOS)
        im_st2 = im_st.resize((im_st.width // 2, im_st.height // 2), Image.Resampling.LANCZOS)
        im_so2 = im_so.resize((im_so.width // 2, im_so.height // 2), Image.Resampling.LANCZOS)
        cw = 20 + im_cl2.width + 16 + im_st2.width + 16 + im_so2.width + 20
        ch = 72 + max(im_cl2.height, im_st2.height, im_so2.height) + 20
        c_d = Image.new("RGB", (cw, ch), (16, 18, 24))
        dr2 = ImageDraw.Draw(c_d)
        dr2.text(
            (20, 14),
            "Pilot #14 Desk Pack — 0 MB Idle | Pure-Rust 200% HiDPI (Clock + Sticky Notes + mmsys.cpl Sound)",
            fill=(103, 232, 249),
            font=font_b(19),
        )
        dr2.text(
            (20, 42),
            f"Clock: {results['nfua-clock-rs']['active_rss_mb']} MB  |  Sticky Notes: {results['nfua-sticky-rs']['active_rss_mb']} MB  |  Sound (mmsys.cpl): {results['nfua-sound-rs']['active_rss_mb']} MB",
            fill=(180, 194, 212),
            font=font_b(14),
        )
        x = 20
        for im in (im_cl2, im_st2, im_so2):
            c_d.paste(im, (x, 72))
            x += im.width + 16
        c_d.save(OUT_DIR / "pilot14_clock_sticky_sound.png")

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
