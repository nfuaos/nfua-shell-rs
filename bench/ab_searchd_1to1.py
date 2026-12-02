#!/usr/bin/env python3
"""Reproducible 5,000-file isolated 1:1 A/B parity & performance benchmark:
Python `nfua-search` (`searchd.py` + `indexer.py`, read-only invocation)
vs Rust `nfua-searchd-rs` (release binary).

Safety & isolation:
- Uses ONLY a private temp directory `/tmp/nfua-rust-lab-searchd-1to1-<pid>`,
  cleaned up in `try/finally`.
- Runs every spawned daemon under `prlimit --core=1:1` with completely isolated
  `HOME`, `XDG_*`, `NFUA_SEARCH_*`, and `NFUA_SEARCH_FENCE` env vars so live
  desktop sockets, configs, and real `~` are NEVER touched.
- Reaps any lingering child strictly by PID after verifying `/proc/<pid>/environ`
  contains our unique `NFUA_BENCH_TAG`.
"""

import json
import os
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import time
from pathlib import Path

LAB_ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = LAB_ROOT / "target" / "release" / "nfua-searchd-rs"
PY_SEARCH_DIR = LAB_ROOT.parent / "nfua-search"
PY_SEARCHD = PY_SEARCH_DIR / "searchd.py"
OUT_DIR = LAB_ROOT / "bench" / "out" / "searchd_1to1"
OUT_JSON = OUT_DIR / "results.json"

TARGET_DIRS = 250
FILES_PER_DIR = 20  # 250 * 20 = 5,000 files (+ 250 dirs = 5,250 entries)

AREAS = [
    "projects",
    "documents",
    "photos",
    "music",
    "videos",
    "archives",
    "finance",
    "research",
    "design",
    "notes",
]

DESKTOP_APPS = [
    ("sample-code.desktop", "Sample Code Studio", "Редактор Коду", "code;editor;ide;", "/usr/bin/true %F"),
    ("photo-studio.desktop", "Photo Studio", "Фото Студія", "image;picture;raw;", "/usr/bin/true %F"),
    ("system-monitor.desktop", "System Monitor", "Монітор Системи", "cpu;memory;tasks;", "/usr/bin/true"),
    ("audio-mixer.desktop", "Audio Mixer", "Аудіо Мікшер", "sound;volume;pulse;", "/usr/bin/true"),
    ("archive-tool.desktop", "Archive Manager", "Архіватор", "zip;tar;extract;", "/usr/bin/true %F"),
    ("media-player.desktop", "Media Player", "Медіа Плеєр", "video;movie;audio;", "/usr/bin/true %U"),
    ("text-pad.desktop", "Plain Text Pad", "Текстовий Блокнот", "notes;txt;write;", "/usr/bin/true %F"),
    ("calc-pro.desktop", "Desktop Calculator", "Калькулятор", "math;numbers;", "/usr/bin/true"),
    ("terminal-emu.desktop", "Command Terminal", "Термінал", "shell;bash;console;", "/usr/bin/true"),
    ("file-browser.desktop", "File Explorer", "Файловий Менеджер", "files;folders;", "/usr/bin/true %U"),
]

BENCH_QUERIES = [
    # Short prefixes
    "ph",
    "pr",
    "qu",
    "au",
    # Exact / prefix filenames
    "quarterly_report_0042",
    "photo_holiday_0123",
    "invoice_2026_0088",
    "project_alpha_0077",
    "audio_track_0200",
    "clip_demo_0055",
    "schema_spec_0091",
    "budget_sheet_0033",
    "design_mockup_0111",
    "readme_guide_0015",
    # Multi-word & path-spread
    "projects alpha",
    "photos holiday",
    "finance invoice",
    "documents quarterly report",
    "music audio track",
    "research summary",
    # Ukrainian / Cyrillic + localized app + wrong keyboard layout
    "Привіт",
    "Фото Київ",
    "Звіт",
    "Нотатки",
    "Привіт_документ_0010",
    "ghbdsn",
    "Фото Студія",
    # Applications & Settings
    "Photo Studio",
    "Sample Code",
    "Audio Mixer",
    "apps:Archive",
    "apps:Terminal",
    "Display",
    "settings:Sound",
    # Content search
    "quantum_lantern_calibration",
    "соняшник_архів_2026",
    "zephyr telemetry pipeline",
    # Prefix filters
    "docs:quarterly",
    "pictures:holiday",
    # Calculator, base, unit & currency conversions
    "25 * 4 + 17",
    "15% of 200",
    "15% від 200",
    "sqrt(144) + 2^3",
    "255 to hex",
    "100 C to F",
    "1024 MiB in GiB",
    "$100 to UAH",
    # Fuzzy typo
    "quartrely",
    # URL
    "https://nfua.dev/docs",
    # Multi-word filename + number
    "photo holiday 0123",
]
assert len(BENCH_QUERIES) == 50


def build_fixture(bench_root: Path):
    """Create a deterministic 5,000-file (5,250-entry) directory tree + 10 mock .desktop apps."""
    files_root = bench_root / "fixture_files"
    xdg_share = bench_root / "xdg_share"
    apps_dir = xdg_share / "applications"
    files_root.mkdir(parents=True, exist_ok=True)
    apps_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(bench_root, 0o755)
    os.chmod(files_root, 0o755)

    for fname, name, name_uk, keywords, exec_cmd in DESKTOP_APPS:
        (apps_dir / fname).write_text(
            f"[Desktop Entry]\nType=Application\nName={name}\nName[uk]={name_uk}\n"
            f"Keywords={keywords}\nExec={exec_cmd}\nIcon=application-x-executable\n",
            encoding="utf-8",
        )
    (apps_dir / "hidden-helper.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=Hidden Bench Helper\n"
        "Exec=/usr/bin/true\nNoDisplay=true\n",
        encoding="utf-8",
    )

    t0 = time.perf_counter()
    dirs = []
    for area in AREAS:
        area_dir = files_root / area
        area_dir.mkdir(exist_ok=True)
        dirs.append(area_dir)
        for bi in range(24):
            sub = area_dir / f"grp_{bi:03d}"
            sub.mkdir(exist_ok=True)
            dirs.append(sub)
    assert len(dirs) == TARGET_DIRS

    templates = [
        ("quarterly_report_{n:04d}.txt", True),
        ("photo_holiday_{n:04d}.png", False),
        ("invoice_2026_{n:04d}.pdf", False),
        ("project_alpha_{n:04d}.rs", False),
        ("audio_track_{n:04d}.mp3", False),
        ("clip_demo_{n:04d}.mp4", False),
        ("schema_spec_{n:04d}.json", False),
        ("budget_sheet_{n:04d}.csv", False),
        ("design_mockup_{n:04d}.png", False),
        ("readme_guide_{n:04d}.md", True),
        ("Привіт_документ_{n:04d}.txt", True),
        ("Фото_Київ_{n:04d}.png", False),
        ("Звіт_проєкту_{n:04d}.md", True),
        ("Нотатки_Україна_{n:04d}.txt", True),
        ("module_core_{n:04d}.py", False),
        ("archive_pkg_{n:04d}.zip", False),
        ("meeting_log_{n:04d}.txt", False),
        ("diagram_flow_{n:04d}.jpg", False),
        ("research_summary_{n:04d}.txt", False),
        ("dataset_row_{n:04d}.bin", False),
    ]
    assert len(templates) == FILES_PER_DIR

    content_count = 0
    file_idx = 0
    for di, d in enumerate(dirs):
        for ti, (pat, maybe_text) in enumerate(templates):
            fpath = d / pat.format(n=di)
            if maybe_text and di < 100:
                content_count += 1
                if di == 42 and ti == 0:
                    body = (
                        "Quarterly performance report with quantum_lantern_calibration "
                        "and zephyr telemetry pipeline benchmarks.\n"
                    )
                elif di == 10 and ti == 10:
                    body = (
                        "Привіт! Документ містить ключову фразу соняшник_архів_2026 "
                        "та нотатки про Київ.\n"
                    )
                elif di == 77 and ti == 9:
                    body = (
                        "Engineering guide covering zephyr telemetry pipeline metrics "
                        "and storage throughput analysis.\n"
                    )
                else:
                    body = (
                        f"Synthetic benchmark document #{di} area={d.parent.name} "
                        f"keywords: report notes summary kyiv metrics archive.\n"
                    )
                fpath.write_text(body, encoding="utf-8")
            else:
                fd = os.open(fpath, os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o644)
                os.close(fd)
            file_idx += 1

    # Also add excluded directories to verify ignore parity
    for excl_dir in (".git", "node_modules", "__pycache__"):
        ed = files_root / "projects" / excl_dir
        ed.mkdir(exist_ok=True)
        (ed / "should_not_be_indexed.txt").write_text("excluded marker", encoding="utf-8")

    elapsed = time.perf_counter() - t0
    return {
        "files_root": files_root,
        "xdg_share": xdg_share,
        "apps_dir": apps_dir,
        "dirs": len(dirs),
        "files": file_idx,
        "total_entries": len(dirs) + file_idx,
        "content_files": content_count,
        "apps": len(DESKTOP_APPS),
        "fixture_build_s": round(elapsed, 2),
    }


def read_proc_tree_mem_kb(root_pid: int, env_marker: str):
    """Return (vm_rss_kb, pss_kb, vm_hwm_kb, pids) summed across root_pid + sandbox descendants."""
    pids = set()
    marker_bytes = env_marker.encode("utf-8")
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        try:
            if pid == root_pid:
                pids.add(pid)
                continue
            with open(f"/proc/{pid}/environ", "rb") as f:
                if marker_bytes in f.read():
                    pids.add(pid)
        except OSError:
            continue

    rss_kb = hwm_kb = pss_kb = 0
    alive_pids = []
    for pid in sorted(pids):
        try:
            with open(f"/proc/{pid}/status", "r", encoding="utf-8", errors="ignore") as f:
                for line in f:
                    if line.startswith("VmRSS:"):
                        rss_kb += int(line.split()[1])
                    elif line.startswith("VmHWM:"):
                        hwm_kb += int(line.split()[1])
            with open(f"/proc/{pid}/smaps_rollup", "r", encoding="utf-8", errors="ignore") as f:
                for line in f:
                    if line.startswith("Pss:"):
                        pss_kb += int(line.split()[1])
            alive_pids.append(pid)
        except OSError:
            continue
    return rss_kb, pss_kb, hwm_kb, alive_pids


def safe_reap_sandbox_pids(env_marker: str):
    """Terminate lingering processes whose `/proc/<pid>/environ` matches env_marker."""
    marker_bytes = env_marker.encode("utf-8")
    my_pid = os.getpid()
    targets = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid == my_pid:
            continue
        try:
            with open(f"/proc/{pid}/environ", "rb") as f:
                if marker_bytes in f.read():
                    targets.append(pid)
        except OSError:
            continue
    for pid in targets:
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
    if targets:
        time.sleep(0.2)
    for pid in targets:
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass


def rpc_call(sock_path: Path, req: dict, timeout: float = 5.0):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(timeout)
        s.connect(str(sock_path))
        s.sendall((json.dumps(req) + "\n").encode("utf-8"))
        buf = bytearray()
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            buf.extend(chunk)
            nl = buf.find(b"\n")
            if nl != -1:
                return json.loads(buf[:nl].decode("utf-8"))
    return None


def collect_items(resp: dict):
    out = []
    if isinstance(resp.get("best"), dict):
        out.append(resp["best"])
    if isinstance(resp.get("items"), list):
        out.extend(resp["items"])
    if isinstance(resp.get("groups"), list):
        for g in resp["groups"]:
            if isinstance(g, dict) and isinstance(g.get("items"), list):
                out.extend(g["items"])
    return out


def bench_engine(name: str, cmd_argv: list, fixture: dict, run_root: Path):
    home_dir = run_root / "home"
    cfg_dir = run_root / "config"
    cache_dir = run_root / "cache"
    data_dir = run_root / "data"
    runtime_dir = run_root / "runtime"
    xdg_share = run_root / "xdg_share"
    shutil.copytree(fixture["xdg_share"], xdg_share)

    for d in (home_dir, cfg_dir, cache_dir, data_dir, runtime_dir):
        d.mkdir(parents=True, exist_ok=True)
    os.chmod(runtime_dir, 0o700)

    sock_path = runtime_dir / "bench-search.sock"
    cfg = {
        "version": 1,
        "locations": [str(fixture["files_root"])],
        "exclude_names": [".git", "node_modules", "__pycache__"],
        "exclude_paths": [],
        "memory_cap": "off",
        "content": {
            "enabled": True,
            "skip_private": False,
            "max_text_kb": 1024,
            "max_words_kb": 64,
        },
        "watch": {
            "enabled": True,
            "max_watches": 8192,
        },
    }
    (cfg_dir / "config.json").write_text(json.dumps(cfg, indent=2), encoding="utf-8")

    env_marker = f"NFUA_BENCH_TAG={name}_{os.getpid()}"
    env = {
        "PATH": "/usr/bin:/bin",
        "HOME": str(home_dir),
        "XDG_CONFIG_HOME": str(run_root / "xdg_cfg"),
        "XDG_CACHE_HOME": str(cache_dir),
        "XDG_DATA_HOME": str(xdg_share),
        "XDG_DATA_DIRS": str(xdg_share),
        "XDG_RUNTIME_DIR": str(runtime_dir),
        "NFUA_SEARCH_CONFIG_DIR": str(cfg_dir),
        "NFUA_SEARCH_CACHE_DIR": str(cache_dir),
        "NFUA_SEARCH_DATA_DIR": str(data_dir),
        "NFUA_SEARCH_RUNTIME_DIR": str(runtime_dir),
        "NFUA_SEARCH_SOCKET": str(sock_path),
        "NFUA_SEARCH_FENCE": str(fixture["files_root"]),
        "NFUA_BENCH_TAG": f"{name}_{os.getpid()}",
        "LANG": "en_US.UTF-8",
        "LC_ALL": "C.UTF-8",
    }

    full_cmd = ["prlimit", "--core=1:1", "--"] + cmd_argv
    stderr_log = run_root / "stderr.log"
    proc = None
    live_file = fixture["files_root"] / "projects" / "grp_001" / f"live_beacon_{name}_{os.getpid()}.txt"
    live_desktop = xdg_share / "applications" / f"live-beacon-{name}.desktop"

    try:
        t_launch = time.perf_counter()
        with open(stderr_log, "wb") as errf:
            proc = subprocess.Popen(
                full_cmd,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=errf,
            )

        # 1. Cold start to ready socket
        cold_start_ms = None
        deadline = time.perf_counter() + 20.0
        while time.perf_counter() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(
                    f"{name} exited early ({proc.returncode}): {stderr_log.read_text(errors='replace')}"
                )
            try:
                r = rpc_call(sock_path, {"op": "ping", "id": 1}, timeout=1.0)
                if r and r.get("ok"):
                    cold_start_ms = (time.perf_counter() - t_launch) * 1000.0
                    break
            except OSError:
                pass
            time.sleep(0.002)
        if cold_start_ms is None:
            raise RuntimeError(f"{name} failed to answer ping within 20s")

        # 2. Wait for full 5k indexing + content indexing to finish
        peak_rss_kb = 0
        peak_hwm_kb = 0
        index_done_ms = None
        final_status = None
        deadline = time.perf_counter() + 90.0
        while time.perf_counter() < deadline:
            rss_kb, _, hwm_kb, _ = read_proc_tree_mem_kb(proc.pid, env_marker)
            peak_rss_kb = max(peak_rss_kb, rss_kb)
            peak_hwm_kb = max(peak_hwm_kb, hwm_kb)
            try:
                st = rpc_call(sock_path, {"op": "status", "id": 2}, timeout=5.0)
                if st and st.get("ok"):
                    idx_state = st.get("indexer", {}).get("state")
                    entries = st.get("stats", {}).get("entries", 0)
                    pending = st.get("stats", {}).get("pending_content", 0)
                    if idx_state == "idle" and entries >= 5200 and pending == 0:
                        index_done_ms = (time.perf_counter() - t_launch) * 1000.0
                        final_status = st
                        break
            except OSError:
                pass
            time.sleep(0.015)
        if index_done_ms is None:
            raise RuntimeError(f"{name} timed out waiting for 5k index completion: {final_status}")

        # Settle briefly then measure idle VmRSS & PSS
        time.sleep(0.6)
        idle_rss_kb, idle_pss_kb, post_hwm_kb, alive_pids = read_proc_tree_mem_kb(
            proc.pid, env_marker
        )
        peak_rss_kb = max(peak_rss_kb, idle_rss_kb)
        peak_hwm_kb = max(peak_hwm_kb, post_hwm_kb)

        # 3. Warm query latency over 50 diverse queries (1 warm-up + 4 passes = 200 queries)
        for q in BENCH_QUERIES[:10]:
            rpc_call(sock_path, {"op": "search", "id": 10, "q": q})

        e2e_latencies_ms = []
        server_took_ms = []
        sample_responses = {}
        req_id = 100
        for rep in range(4):
            for q in BENCH_QUERIES:
                req_id += 1
                tq0 = time.perf_counter()
                resp = rpc_call(sock_path, {"op": "search", "id": req_id, "q": q})
                dt_ms = (time.perf_counter() - tq0) * 1000.0
                e2e_latencies_ms.append(dt_ms)
                if resp and isinstance(resp.get("took_ms"), (int, float)):
                    server_took_ms.append(float(resp["took_ms"]))
                if rep == 0 and resp is not None:
                    sample_responses[q] = resp

        # Check covers & snippet parity
        cov = rpc_call(sock_path, {"op": "covers", "id": 850, "path": str(fixture["files_root"])})
        q42 = fixture["files_root"] / "documents" / "grp_016" / "quarterly_report_0042.txt"
        # Find actual path of quarterly_report_0042.txt from search result
        hit42 = next(
            (it for it in collect_items(sample_responses.get("quarterly_report_0042", {}))
             if it.get("name") == "quarterly_report_0042.txt"),
            None,
        )
        snip = (
            rpc_call(sock_path, {"op": "snippet", "id": 851, "path": hit42["path"], "q": "quantum_lantern"})
            if hit42 and hit42.get("path")
            else {"lines": []}
        )

        # 4. Incremental inotify pickup latency: new file
        t_f0 = time.perf_counter()
        live_file.write_text("incremental inotify benchmark file\n", encoding="utf-8")
        file_pickup_ms = None
        deadline = time.perf_counter() + 10.0
        while time.perf_counter() < deadline:
            r = rpc_call(sock_path, {"op": "search", "id": 900, "q": live_file.stem})
            if r and any(it.get("name") == live_file.name for it in collect_items(r)):
                file_pickup_ms = (time.perf_counter() - t_f0) * 1000.0
                break
            time.sleep(0.002)

        # 5. Incremental inotify pickup latency: new .desktop app
        t_a0 = time.perf_counter()
        live_desktop.write_text(
            f"[Desktop Entry]\nType=Application\nName=Live Beacon {name}\n"
            "Exec=/usr/bin/true\nIcon=utilities-terminal\n",
            encoding="utf-8",
        )
        app_pickup_ms = None
        deadline = time.perf_counter() + 10.0
        while time.perf_counter() < deadline:
            r = rpc_call(sock_path, {"op": "search", "id": 901, "q": f"Live Beacon {name}"})
            if r and any(
                it.get("type") == "app" and it.get("name") == f"Live Beacon {name}"
                for it in collect_items(r)
            ):
                app_pickup_ms = (time.perf_counter() - t_a0) * 1000.0
                break
            time.sleep(0.002)

        # Clean quit
        try:
            rpc_call(sock_path, {"op": "quit", "id": 999}, timeout=2.0)
        except OSError:
            pass
        try:
            proc.wait(timeout=3.0)
        except subprocess.TimeoutExpired:
            pass

        def pct(vals, p):
            if not vals:
                return None
            s = sorted(vals)
            idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
            return round(s[idx], 3)

        entries = final_status.get("stats", {}).get("entries", 0)
        files_per_sec = round(entries / (index_done_ms / 1000.0), 1) if index_done_ms > 0 else 0.0

        parity_queries = [
            "Photo Studio",
            "Фото Студія",
            "Display",
            "quarterly_report_0042",
            "photo holiday 0123",
            "Привіт",
            "ghbdsn",
            "quantum_lantern_calibration",
            "соняшник_архів_2026",
            "25 * 4 + 17",
            "15% від 200",
            "255 to hex",
            "100 C to F",
            "1024 MiB in GiB",
            "$100 to UAH",
            "quartrely",
        ]
        parity_summary = {}
        for kq in parity_queries:
            r = sample_responses.get(kq, {})
            items = collect_items(r)
            parity_summary[kq] = {
                "keys": sorted(r.keys()),
                "best_type": r.get("best", {}).get("type") if isinstance(r.get("best"), dict) else None,
                "best_name": r.get("best", {}).get("name") if isinstance(r.get("best"), dict) else None,
                "hit_count": len(items),
            }

        return {
            "engine": name,
            "process_count_steady": len(alive_pids),
            "cold_start_ms": round(cold_start_ms, 2),
            "index_5k_ms": round(index_done_ms, 2),
            "index_entries": entries,
            "index_files_per_sec": files_per_sec,
            "content_docs": final_status.get("stats", {}).get("content_docs", 0),
            "watches_active": final_status.get("indexer", {}).get("watches", 0),
            "peak_rss_mb": round(peak_rss_kb / 1024.0, 2),
            "peak_hwm_mb": round(peak_hwm_kb / 1024.0, 2),
            "idle_rss_mb": round(idle_rss_kb / 1024.0, 2),
            "idle_pss_mb": round(idle_pss_kb / 1024.0, 2),
            "query_e2e_ms": {
                "count": len(e2e_latencies_ms),
                "p50": pct(e2e_latencies_ms, 50),
                "p95": pct(e2e_latencies_ms, 95),
                "max": round(max(e2e_latencies_ms), 3),
                "mean": round(statistics.mean(e2e_latencies_ms), 3),
            },
            "query_server_took_ms": {
                "p50": pct(server_took_ms, 50),
                "p95": pct(server_took_ms, 95),
                "max": round(max(server_took_ms), 3) if server_took_ms else None,
            },
            "inotify_new_file_ms": round(file_pickup_ms, 2) if file_pickup_ms is not None else None,
            "inotify_new_desktop_ms": round(app_pickup_ms, 2) if app_pickup_ms is not None else None,
            "covers_ok": bool(cov and cov.get("covered")),
            "snippet_lines": len((snip or {}).get("lines") or []),
            "parity_summary": parity_summary,
        }
    finally:
        if live_file.exists():
            try:
                live_file.unlink()
            except OSError:
                pass
        safe_reap_sandbox_pids(env_marker)
        if proc is not None and proc.poll() is None:
            try:
                proc.kill()
                proc.wait(timeout=2)
            except OSError:
                pass


def main():
    if not RUST_BIN.exists():
        print(f"ERROR: Rust release binary missing at {RUST_BIN}", file=sys.stderr)
        return 1
    if not PY_SEARCHD.exists():
        print(f"ERROR: Python reference searchd missing at {PY_SEARCHD}", file=sys.stderr)
        return 1

    bench_root = Path(f"/tmp/nfua-rust-lab-searchd-1to1-{os.getpid()}")
    if bench_root.exists():
        shutil.rmtree(bench_root)
    bench_root.mkdir(parents=True)

    try:
        print(f"[1/4] Building 5,000-file synthetic fixture in {bench_root} ...", flush=True)
        fixture = build_fixture(bench_root)
        print(
            f"      Built {fixture['files']} files + {fixture['dirs']} dirs "
            f"({fixture['total_entries']} entries, {fixture['content_files']} text docs, "
            f"{fixture['apps']} apps) in {fixture['fixture_build_s']} s",
            flush=True,
        )

        print("[2/4] Benchmarking Python nfua-search (searchd.py + indexer.py) ...", flush=True)
        py_res = bench_engine(
            "python_nfua_search",
            ["/usr/bin/python3", str(PY_SEARCHD)],
            fixture,
            bench_root / "run_python",
        )
        print(
            f"      Python: cold={py_res['cold_start_ms']}ms, "
            f"index5k={py_res['index_5k_ms']}ms ({py_res['index_files_per_sec']} entries/s), "
            f"idle RSS={py_res['idle_rss_mb']}MB / PSS={py_res['idle_pss_mb']}MB, "
            f"query e2e p50={py_res['query_e2e_ms']['p50']}ms p95={py_res['query_e2e_ms']['p95']}ms "
            f"(server p50={py_res['query_server_took_ms']['p50']}ms)",
            flush=True,
        )

        print("[3/4] Benchmarking Rust nfua-searchd-rs (release binary) ...", flush=True)
        rs_res = bench_engine(
            "rust_nfua_searchd_rs",
            [str(RUST_BIN), "--daemon"],
            fixture,
            bench_root / "run_rust",
        )
        print(
            f"      Rust:   cold={rs_res['cold_start_ms']}ms, "
            f"index5k={rs_res['index_5k_ms']}ms ({rs_res['index_files_per_sec']} entries/s), "
            f"idle RSS={rs_res['idle_rss_mb']}MB / PSS={rs_res['idle_pss_mb']}MB, "
            f"query e2e p50={rs_res['query_e2e_ms']['p50']}ms p95={rs_res['query_e2e_ms']['p95']}ms "
            f"(server p50={rs_res['query_server_took_ms']['p50']}ms)",
            flush=True,
        )

        # Verify 1:1 parity across key queries
        parity_mismatches = []
        for kq, py_p in py_res["parity_summary"].items():
            rs_p = rs_res["parity_summary"].get(kq, {})
            if py_p["keys"] != rs_p.get("keys"):
                parity_mismatches.append(f"{kq}: schema keys mismatch {py_p['keys']} vs {rs_p.get('keys')}")
            if py_p["best_type"] != rs_p.get("best_type"):
                parity_mismatches.append(
                    f"{kq}: best_type mismatch {py_p['best_type']} vs {rs_p.get('best_type')}"
                )
            if py_p["best_name"] != rs_p.get("best_name"):
                parity_mismatches.append(
                    f"{kq}: best_name mismatch {py_p['best_name']!r} vs {rs_p.get('best_name')!r}"
                )

        ratios = {
            "cold_start_speedup": round(py_res["cold_start_ms"] / max(rs_res["cold_start_ms"], 0.01), 2),
            "index_5k_speedup": round(py_res["index_5k_ms"] / max(rs_res["index_5k_ms"], 0.01), 2),
            "peak_hwm_reduction": round(py_res["peak_hwm_mb"] / max(rs_res["peak_hwm_mb"], 0.01), 2),
            "idle_rss_reduction": round(py_res["idle_rss_mb"] / max(rs_res["idle_rss_mb"], 0.01), 2),
            "idle_pss_reduction": round(py_res["idle_pss_mb"] / max(rs_res["idle_pss_mb"], 0.01), 2),
            "query_e2e_p50_speedup": round(
                py_res["query_e2e_ms"]["p50"] / max(rs_res["query_e2e_ms"]["p50"], 0.001), 2
            ),
            "query_e2e_p95_speedup": round(
                py_res["query_e2e_ms"]["p95"] / max(rs_res["query_e2e_ms"]["p95"], 0.001), 2
            ),
        }

        payload = {
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "fixture": {k: v for k, v in fixture.items() if not isinstance(v, Path)},
            "python": py_res,
            "rust": rs_res,
            "ratios": ratios,
            "parity_mismatches": parity_mismatches,
        }

        OUT_DIR.mkdir(parents=True, exist_ok=True)
        OUT_JSON.write_text(json.dumps(payload, indent=2, ensure_ascii=False), encoding="utf-8")
        print(f"[4/4] Saved results to {OUT_JSON}", flush=True)
        print(f"      Ratios: {json.dumps(ratios)}", flush=True)
        print(f"      Parity mismatches ({len(parity_mismatches)}): {parity_mismatches}", flush=True)
        return 0
    finally:
        if bench_root.exists():
            shutil.rmtree(bench_root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
