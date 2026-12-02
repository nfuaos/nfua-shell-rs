#!/usr/bin/env python3
"""Pilot #12 A/B Benchmark: Gaming Flagship Pack (overlay, gamemode, games).

Strictly isolated on private 4K Xvfb (:120..:199) + temp HOME/XDG_RUNTIME_DIR + prlimit --core=1:1.
Measures:
  - nfua-overlay-rs: hidden daemon RSS/PSS (< 5 MB target!), open ms, active RSS/PSS, post-hide RSS/PSS
  - nfua-gamemode-rs: toggle latency + isolated state check
  - nfua-games-rs: 0.0 MB idle, active RSS/PSS, cold open ms, real Steam/Heroic/Lutris parse
Saves:
  - bench/out/pilot12/pilot12_games_library.png
  - bench/out/pilot12/pilot12_overlay.png
  - bench/out/pilot12/results.json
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
OUT_DIR = LAB_ROOT / "bench" / "out" / "pilot12"
REL = LAB_ROOT / "target" / "release"
REAL_HOME = Path.home()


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


def add_banner(src: Path, dst: Path, title: str) -> None:
    im = Image.open(src).convert("RGB")
    im2 = im.resize((im.width // 2, im.height // 2), Image.Resampling.LANCZOS)
    c = Image.new("RGB", (im2.width + 40, im2.height + 64), (16, 18, 24))
    dr = ImageDraw.Draw(c)
    dr.text((20, 16), title, fill=(103, 232, 249), font=font_b(17))
    c.paste(im2, (20, 48))
    c.save(dst)


def main() -> int:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-p12-"))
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
        }

        # 1. nfua-overlay-rs: hidden daemon RSS/PSS + show/hide + shot
        ov_bin = REL / "nfua-overlay-rs"
        p_ov = subprocess.Popen(
            ["prlimit", "--core=1:1", str(ov_bin), "--daemon"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_ov)
        time.sleep(0.25)
        ov_hid_rss, ov_hid_pss = mem_mb(p_ov.pid)
        subprocess.run(["prlimit", "--core=1:1", str(ov_bin), "--show"], env=env, check=False)
        time.sleep(0.2)
        ov_act_rss, ov_act_pss = mem_mb(p_ov.pid)
        subprocess.run(["prlimit", "--core=1:1", str(ov_bin), "--hide"], env=env, check=False)
        time.sleep(0.2)
        ov_post_rss, ov_post_pss = mem_mb(p_ov.pid)
        reap(p_ov)

        ov_shot_raw = tmp / "overlay.png"
        ov_j = json.loads(
            subprocess.check_output(["prlimit", "--core=1:1", str(ov_bin), "--shot", str(ov_shot_raw)], env=env).decode()
        )
        add_banner(
            ov_shot_raw,
            OUT_DIR / "pilot12_overlay.png",
            f"nfua-overlay-rs Alt+Z HUD (Hidden {ov_hid_rss} MB RSS / {ov_hid_pss} MB PSS | Post-hide {ov_post_rss} MB | Open {ov_j['open_ms']} ms)",
        )

        # 2. nfua-gamemode-rs toggle latency (strictly isolated temp XDG_CONFIG_HOME)
        gm_bin = REL / "nfua-gamemode-rs"
        t0 = time.monotonic()
        gm_out = subprocess.check_output(["prlimit", "--core=1:1", str(gm_bin), "--on"], env=env).decode()
        gm_ms = round((time.monotonic() - t0) * 1000.0, 2)
        gm_j = json.loads(gm_out)

        # 3. nfua-games-rs (read-only scan of REAL_HOME Steam library if present, else showcase)
        g_bin = REL / "nfua-games-rs"
        g_env = dict(env, NFUA_GAMES_HOME=str(REAL_HOME))
        g_shot_raw = tmp / "games.png"
        g_j = json.loads(
            subprocess.check_output(["prlimit", "--core=1:1", str(g_bin), "--shot", str(g_shot_raw)], env=g_env).decode()
        )
        p_g = subprocess.Popen(
            ["prlimit", "--core=1:1", str(g_bin)],
            env=g_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_g)
        time.sleep(0.3)
        g_rss, g_pss = mem_mb(p_g.pid)
        reap(p_g)

        add_banner(
            g_shot_raw,
            OUT_DIR / "pilot12_games_library.png",
            f"nfua-games-rs (0 MB idle | Active {g_rss} MB RSS / {g_pss} MB PSS | {g_j['games']} games parsed | R22 + R23 Apply & Play)",
        )

        results = {
            "nfua-overlay-rs": {
                "binary_kb": round(ov_bin.stat().st_size / 1024.0, 1),
                "hidden_startup_rss_mb": ov_hid_rss,
                "hidden_startup_pss_mb": ov_hid_pss,
                "active_rss_mb": ov_act_rss,
                "active_pss_mb": ov_act_pss,
                "post_hide_rss_mb": ov_post_rss,
                "post_hide_pss_mb": ov_post_pss,
                "open_ms": ov_j["open_ms"],
            },
            "nfua-gamemode-rs": {
                "binary_kb": round(gm_bin.stat().st_size / 1024.0, 1),
                "idle_rss_mb": 0.0,
                "toggle_ms": gm_ms,
                "active": gm_j["active"],
            },
            "nfua-games-rs": {
                "binary_kb": round(g_bin.stat().st_size / 1024.0, 1),
                "idle_rss_mb": 0.0,
                "active_rss_mb": g_rss,
                "active_pss_mb": g_pss,
                "open_ms": g_j["open_ms"],
                "games_detected": g_j["games"],
            },
        }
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
