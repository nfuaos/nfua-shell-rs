#!/usr/bin/env python3
"""Side-by-side smoke test of `nfua-wm` and `nfua-sessiond --xsettings-only`.

Runs both release binaries on one private hidden Xvfb (default `:152`, never below `:150`) with an
empty environment, their own home and runtime folder and RLIMIT_CORE = 1. Processes are ended by
their own pid only. Needs Python's standard library, libX11 and Xvfb.

    python3 bench/beta3_smoke.py [--bin-dir target/release] [--display 152] [--fallback]

`--fallback` also lets the distribution's `xfwm4 --replace` take over, on a private D-Bus daemon.
"""

import argparse
import ctypes as C
import json
import os
import resource
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
X = C.CDLL("libX11.so.6")
X.XOpenDisplay.restype = C.c_void_p
for name, res, args in [
    ("XDefaultRootWindow", C.c_ulong, [C.c_void_p]),
    ("XInternAtom", C.c_ulong, [C.c_void_p, C.c_char_p, C.c_int]),
    ("XGetSelectionOwner", C.c_ulong, [C.c_void_p, C.c_ulong]),
    ("XCreateSimpleWindow", C.c_ulong,
     [C.c_void_p, C.c_ulong, C.c_int, C.c_int, C.c_uint, C.c_uint, C.c_uint, C.c_ulong, C.c_ulong]),
    ("XMapWindow", C.c_int, [C.c_void_p, C.c_ulong]),
    ("XSync", C.c_int, [C.c_void_p, C.c_int]),
    ("XFree", C.c_int, [C.c_void_p]),
    ("XCloseDisplay", C.c_int, [C.c_void_p]),
    ("XQueryTree", C.c_int, [C.c_void_p, C.c_ulong] + [C.c_void_p] * 4),
    ("XGetWindowProperty", C.c_int,
     [C.c_void_p, C.c_ulong, C.c_ulong, C.c_long, C.c_long, C.c_int, C.c_ulong] + [C.c_void_p] * 5),
]:
    getattr(X, name).restype = res
    getattr(X, name).argtypes = args
# A window may vanish between two requests: that must not end this process.
HANDLER = C.CFUNCTYPE(C.c_int, C.c_void_p, C.c_void_p)(lambda _d, _e: 0)
X.XSetErrorHandler(HANDLER)


class Screen:
    def __init__(self, name):
        self.d = X.XOpenDisplay(name.encode())
        if not self.d:
            raise OSError(f"cannot open {name}")
        self.root = X.XDefaultRootWindow(self.d)

    def atom(self, name):
        return X.XInternAtom(self.d, name.encode(), 0)

    def owner(self, selection):
        return X.XGetSelectionOwner(self.d, self.atom(selection))

    def prop(self, win, name):
        """Property value: bytes (format 8), list of numbers (format 32) or None."""
        kind, fmt, n, rest, data = C.c_ulong(), C.c_int(), C.c_ulong(), C.c_ulong(), C.c_void_p()
        bad = X.XGetWindowProperty(self.d, win, self.atom(name), 0, 1 << 18, 0, 0, C.byref(kind),
                                   C.byref(fmt), C.byref(n), C.byref(rest), C.byref(data))
        if bad or not kind.value:
            return None
        try:
            if fmt.value == 32:
                return list((C.c_ulong * n.value).from_address(data.value)) if n.value else []
            return C.string_at(data.value, n.value)
        finally:
            if data.value:
                X.XFree(data)

    def parent(self, win):
        root, parent, kids, n = C.c_ulong(), C.c_ulong(), C.c_void_p(), C.c_uint()
        if not X.XQueryTree(self.d, win, C.byref(root), C.byref(parent), C.byref(kids), C.byref(n)):
            return 0
        if kids.value:
            X.XFree(kids)
        return parent.value

    def window(self):
        win = X.XCreateSimpleWindow(self.d, self.root, 300, 200, 800, 500, 0, 0, 0xFFFFFF)
        X.XMapWindow(self.d, win)
        X.XSync(self.d, 0)
        return win


def xsettings(raw):
    """Decode `_XSETTINGS_SETTINGS` (either byte order)."""
    order = ">" if raw[0] == 1 else "<"
    count, at, out = struct.unpack_from(order + "I", raw, 8)[0], 12, {}
    pad = lambda n: (n + 3) & ~3
    for _ in range(count):
        kind, length = struct.unpack_from(order + "BxH", raw, at)
        name = raw[at + 4:at + 4 + length].decode()
        at += 4 + pad(length) + 4
        if kind == 0:
            out[name] = struct.unpack_from(order + "i", raw, at)[0]
            at += 4
        elif kind == 1:
            size = struct.unpack_from(order + "I", raw, at)[0]
            out[name] = raw[at + 4:at + 4 + size].decode()
            at += 4 + pad(size)
        else:
            out[name] = struct.unpack_from(order + "4H", raw, at)
            at += 8
    assert at == len(raw), "trailing bytes in _XSETTINGS_SETTINGS"
    return out


def resources(screen):
    raw = (screen.prop(screen.root, "RESOURCE_MANAGER") or b"").decode()
    return {k: v.strip() for k, _, v in (line.partition(":") for line in raw.splitlines())}


def wait(what, f, seconds=10):
    end = time.monotonic() + seconds
    while True:
        value = f()
        if value:
            return value
        if time.monotonic() > end:
            raise AssertionError(f"timed out: {what}")
        time.sleep(0.02)


def wakeups(pid):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("voluntary_ctxt_switches"):
            return int(line.split()[1])
    return 0


def cpu_ticks(pid):
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return int(fields[11]) + int(fields[12])


def leftovers(marker):
    found = []
    for p in Path("/proc").glob("[0-9]*"):
        try:
            if marker in (p / "environ").read_bytes() and int(p.name) != os.getpid():
                found.append(int(p.name))
        except OSError:
            pass
    return found


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin-dir", type=Path, default=REPO / "target/release")
    ap.add_argument("--display", type=int, default=152)
    ap.add_argument("--fallback", action="store_true")
    opt = ap.parse_args()
    if opt.display < 150:
        ap.error("only private displays from :150 up")
    for path in (f"/tmp/.X{opt.display}-lock", f"/tmp/.X11-unix/X{opt.display}"):
        if os.path.exists(path):
            sys.exit(f"display :{opt.display} is taken ({path})")

    box = Path(tempfile.mkdtemp(prefix="nfua-smoke-"))
    conf, display = box / "config/nfua", f":{opt.display}"
    for d in ("home", "run", "config/nfua/shell"):
        (box / d).mkdir(parents=True)
    (box / "run").chmod(0o700)
    (conf / "shell/scale.json").write_text('{"scale": 2.0}')
    (conf / "shell/theme.json").write_text('{"apps": "dark", "shell": "dark"}')
    env = {
        "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "HOME": str(box / "home"), "DISPLAY": display,
        "XDG_RUNTIME_DIR": str(box / "run"), "XDG_CONFIG_HOME": str(box / "config"),
        "XDG_CACHE_HOME": str(box / "cache"), "NFUA_HARNESS": "1", "NFUA_SMOKE": str(box),
        "DBUS_SESSION_BUS_ADDRESS": f"unix:path={box}/run/no-bus",
    }
    procs, checks = [], []

    def start(*cmd, **kw):
        p = subprocess.Popen(
            [str(c) for c in cmd], env=kw.pop("env", env), stdin=subprocess.DEVNULL,
            preexec_fn=lambda: resource.setrlimit(resource.RLIMIT_CORE, (1, 1)), **kw)
        procs.append(p)
        return p

    def ok(what, good, detail=""):
        checks.append(bool(good))
        print(f"{'PASS' if good else 'FAIL'}  {what}{f'  [{detail}]' if detail != '' else ''}", flush=True)

    def stop(p):
        p.send_signal(signal.SIGTERM)
        return p.wait(10)

    def status(binary):
        out = subprocess.run([str(opt.bin_dir / binary), "--status"], env=env, capture_output=True, timeout=10)
        return json.loads(out.stdout or b"{}")

    try:
        xvfb = start("Xvfb", display, "-screen", "0", "3840x2160x24", "-nolisten", "tcp", "-noreset",
                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        wait("Xvfb", lambda: os.path.exists(f"/tmp/.X11-unix/X{opt.display}") and xvfb.poll() is None)
        s = wait("X connection", lambda: Screen(display))

        wm = start(opt.bin_dir / "nfua-wm")
        wm_owner = wait("WM_S0", lambda: s.owner("WM_S0"))
        sess = start(opt.bin_dir / "nfua-sessiond", "--xsettings-only")
        xs_owner = wait("_XSETTINGS_S0", lambda: s.owner("_XSETTINGS_S0"))
        wait("settings", lambda: s.prop(xs_owner, "_XSETTINGS_SETTINGS") and resources(s).get("Xft.dpi"))

        ok("WM_S0 is owned", wm_owner, hex(wm_owner))
        ok("_XSETTINGS_S0 is owned by another window", xs_owner and xs_owner != wm_owner, hex(xs_owner))
        check = wait("_NET_SUPPORTING_WM_CHECK", lambda: s.prop(s.root, "_NET_SUPPORTING_WM_CHECK"))[0]
        ok("_NET_SUPPORTING_WM_CHECK names nfua-wm with its pid",
           s.prop(check, "_NET_WM_NAME") == b"nfua-wm" and s.prop(check, "_NET_WM_PID") == [wm.pid])
        # The scale is split: whole part = window factor, rest = DPI. So 200 % is 2 x 96, 150 % is 1 x 144.
        values = xsettings(s.prop(xs_owner, "_XSETTINGS_SETTINGS"))
        ok("XSETTINGS: 200 %", values.get("Gdk/WindowScalingFactor") == 2 and values.get("Xft/DPI") == 96 * 1024,
           f"{len(values)} values, factor {values.get('Gdk/WindowScalingFactor')}, Xft/DPI {values.get('Xft/DPI')}")
        res = resources(s)
        ok("RESOURCE_MANAGER: same DPI, cursor for 200 %", res.get("Xft.dpi") == "96" and res.get("Xcursor.size") == "64",
           ", ".join(f"{k}={v}" for k, v in res.items()))

        win = s.window()
        frame = wait("frame", lambda: s.parent(win) not in (0, s.root) and s.parent(win))
        ok("a client window is framed", frame, hex(frame))
        ok("both answer --status", status("nfua-wm").get("display") and
           status("nfua-sessiond").get("mode") == "xsettings-only")

        # The whole folder is replaced while both programs watch it.
        fresh = conf / "shell.new"
        shutil.copytree(conf / "shell", fresh)
        (fresh / "scale.json").write_text('{"scale": 1.5}')
        (conf / "shell").rename(conf / "shell.old")
        fresh.rename(conf / "shell")
        wait("new DPI", lambda: resources(s).get("Xft.dpi") == "144")
        wait("new WM scale", lambda: status("nfua-wm").get("scale") == 1.5)
        ok("replaced settings folder: both follow to 150 %", True)
        time.sleep(0.5)
        for name, p in (("nfua-wm", wm), ("nfua-sessiond", sess)):
            w0, c0 = wakeups(p.pid), cpu_ticks(p.pid)
            time.sleep(2)
            w, c = wakeups(p.pid) - w0, cpu_ticks(p.pid) - c0
            ok(f"{name} is idle after it", w <= 10 and c <= 1, f"{w} wakeups, {c} CPU ticks in 2 s")
        (conf / "shell/scale.json").write_text('{"scale": 2.0}')
        wait("DPI back", lambda: resources(s).get("Xft.dpi") == "96")
        wait("WM scale back", lambda: status("nfua-wm").get("scale") == 2.0)
        ok("a write in the new folder is seen by both", True)
        for name, p in (("nfua-wm", wm), ("nfua-sessiond", sess)):
            roll = Path(f"/proc/{p.pid}/smaps_rollup").read_text().splitlines()
            mem = {l.split()[0]: int(l.split()[1]) for l in roll[1:]}
            print(f"      {name}: RSS {mem['Rss:']} kB, PSS {mem['Pss:']} kB")

        ok("nfua-sessiond ends with 0", (rc := stop(sess)) == 0, rc)
        ok("_XSETTINGS_S0 is free, nfua-wm runs on",
           not s.owner("_XSETTINGS_S0") and s.owner("WM_S0") == wm_owner and wm.poll() is None)

        if opt.fallback:
            addr = f"unix:path={box}/run/bus"
            start("dbus-daemon", "--session", "--nofork", "--nopidfile", f"--address={addr}",
                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            wait("private bus", lambda: (box / "run/bus").exists())
            other = start("xfwm4", "--replace", "--compositor=off", env=env | {"DBUS_SESSION_BUS_ADDRESS": addr},
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            ok("nfua-wm hands over to xfwm4 --replace and ends with 0", (rc := wm.wait(15)) == 0, rc)
            wait("xfwm4 owns WM_S0", lambda: s.owner("WM_S0") not in (0, wm_owner))
            wait("xfwm4 frames the client", lambda: s.parent(win) not in (0, s.root, frame))
            ok("xfwm4 manages the same client window", other.poll() is None)
            wm = start(opt.bin_dir / "nfua-wm", "--replace")
            def back():
                c = s.prop(s.root, "_NET_SUPPORTING_WM_CHECK")
                return c and s.prop(c[0], "_NET_WM_PID") == [wm.pid]
            wait("nfua-wm --replace", back, 15)
            wait("client framed again", lambda: s.parent(win) not in (0, s.root))
            other.wait(15)
            ok("nfua-wm --replace takes it back", wm.poll() is None, f"xfwm4 ended with {other.returncode}")

        ok("nfua-wm ends with 0", (rc := stop(wm)) == 0, rc)
        ok("WM_S0 is free, the client is back on the root window",
           not s.owner("WM_S0") and s.parent(win) == s.root)
        X.XCloseDisplay(s.d)
    except AssertionError as e:
        ok(str(e), False)
    finally:
        # Newest first, so the X server goes last.
        for p in reversed(procs):
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(5)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait()
        marker = f"NFUA_SMOKE={box}\0".encode()
        end = time.monotonic() + 3
        while leftovers(marker) and time.monotonic() < end:
            time.sleep(0.05)
        left = leftovers(marker)
        ok("0 leftover processes", not left, left or "")
        ok("display lock and socket are gone", not os.path.exists(f"/tmp/.X{opt.display}-lock")
           and not os.path.exists(f"/tmp/.X11-unix/X{opt.display}"))
        for pid in left:
            os.kill(pid, signal.SIGKILL)  # ours: the marker is in its environment
        shutil.rmtree(box, ignore_errors=True)
    print(f"{sum(checks)}/{len(checks)} checks passed")
    return 0 if all(checks) else 1


if __name__ == "__main__":
    sys.exit(main())
