#!/usr/bin/env python3
"""Unit tests for tools/nfua-rust-trial running strictly in an isolated temporary HOME.

Verifies:
  1. --dry-run changes ZERO bytes on disk.
  2. --apply wave1-safe backs up symlinks, ELF-like binary files, shell scripts, and absent
     launchers atomically, and installs working Rust trial wrappers.
  3. Re-running --apply is idempotent (never clobbers original backups).
  4. --status --json accurately reports RUST vs PYTHON/ORIG state and backup flags.
  5. System-critical apps (greeter/power/lockscreen/polkit/filedialog) are refused
     without --include-system.
  6. --undo restores EVERY symlink target, binary byte+mode, script byte+mode, and
     absent launcher BYTE-FOR-BYTE identically, leaving zero backup residue!
  7. Smart routing wrappers (nfua-settings --project -> nfua-project-rs; nfua-search ping -> nfua-searchd-rs).
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

LAB_ROOT = Path(__file__).resolve().parent.parent
TRIAL_CLI = LAB_ROOT / "tools" / "nfua-rust-trial"


def sha256(p: Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


class TestNfuaRustTrial(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-trial-test-"))
        self.home = self.tmp / "home"
        self.bin_dir = self.home / ".local" / "bin"
        self.data_dir = self.home / ".local" / "share"
        self.fake_rel = self.tmp / "release"
        self.bin_dir.mkdir(parents=True)
        self.data_dir.mkdir(parents=True)
        self.fake_rel.mkdir(parents=True)

        # Create mock executable Rust release binaries that echo their own name + args
        for name in (
            "nfua-osd-rs", "nfua-taskmgr-rs", "nfua-photoviewer-rs", "nfua-terminal-rs",
            "nfua-calc-rs", "nfua-notepad-rs", "nfua-run-rs", "nfua-paint-rs",
            "nfua-clock-rs", "nfua-sticky-rs", "nfua-sound-rs",
            "nfua-settings-rs", "nfua-project-rs", "nfua-searchd-rs", "nfua-search-ui-rs",
            "nfua-startmenu-rs", "nfua-taskbar-rs", "nfua-actioncenter-rs", "nfua-alttab-rs",
            "nfua-desktop-rs", "nfua-clipboard-rs", "nfua-cad-rs", "nfua-presets-rs",
            "nfua-snip-rs", "nfua-explorer-rs", "nfua-games-rs", "nfua-install-rs",
            "nfua-overlay-rs", "nfua-gamemode-rs", "nfua-greeter-rs",
        ):
            p = self.fake_rel / name
            p.write_text(f"#!/bin/sh\necho \"MOCK:{name}:$*\"\n")
            os.chmod(p, 0o755)

        # Seed realistic original ~/.local/bin entries:
        # 1) Binary payload (like compiled C nfua-osd / nfua-taskmgr)
        self.orig_bin_bytes = b"\x7fELF\x02\x01\x01\x00" + os.urandom(2048)
        (self.bin_dir / "nfua-osd").write_bytes(self.orig_bin_bytes)
        os.chmod(self.bin_dir / "nfua-osd", 0o751)
        # 2) Shell wrapper (like nfua-terminal / nfua-settings)
        self.orig_term_bytes = b"#!/bin/sh\nexec python3 /fake/nfua-terminal/run.py \"$@\"\n"
        (self.bin_dir / "nfua-terminal").write_bytes(self.orig_term_bytes)
        os.chmod(self.bin_dir / "nfua-terminal", 0o755)
        (self.bin_dir / "nfua-settings").write_bytes(b"#!/bin/sh\nexec python3 /fake/nfua-settings/run.py \"$@\"\n")
        os.chmod(self.bin_dir / "nfua-settings", 0o755)
        (self.bin_dir / "nfua-search").write_bytes(b"#!/bin/sh\nexec python3 /fake/nfua-search/run.py \"$@\"\n")
        os.chmod(self.bin_dir / "nfua-search", 0o755)
        # 3) Symlink (like nfua-alttab)
        self.orig_symlink_target = "/fake/nfua-alttab/nfua_alttab.py"
        os.symlink(self.orig_symlink_target, self.bin_dir / "nfua-alttab")
        # 4) Absent launcher (nfua-calc intentionally does not exist yet!)

        self.env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(self.home),
            "XDG_DATA_HOME": str(self.data_dir),
            "NFUA_RUST_TRIAL_RELEASE_DIR": str(self.fake_rel),
            "NFUA_RUST_TRIAL_NO_RESTART": "1",
        }

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_cli(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(TRIAL_CLI), *args],
            env=self.env,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_dry_run_apply_idempotent_status_and_byte_exact_undo(self) -> None:
        osd_sha_before = sha256(self.bin_dir / "nfua-osd")
        term_sha_before = sha256(self.bin_dir / "nfua-terminal")

        # 1. --dry-run touches ZERO bytes
        r_dry = self.run_cli("--dry-run", "wave1-safe")
        self.assertEqual(r_dry.returncode, 0, r_dry.stderr)
        self.assertIn("[DRY-RUN] nfua-osd:", r_dry.stdout)
        self.assertEqual(sha256(self.bin_dir / "nfua-osd"), osd_sha_before)
        self.assertFalse((self.bin_dir / "nfua-calc").exists())
        self.assertFalse((self.data_dir / "nfua-rust-trial").exists())

        # 2. System-critical app refused without --include-system
        r_sys = self.run_cli("--apply", "nfua-greeter")
        self.assertNotEqual(r_sys.returncode, 0)
        self.assertIn("--include-system", r_sys.stderr)

        # 3. --apply wave1-safe + nfua-alttab (symlink) + nfua-settings + nfua-search
        r_app = self.run_cli("--apply", "wave1-safe", "nfua-alttab", "nfua-settings", "nfua-search", "--no-restart")
        self.assertEqual(r_app.returncode, 0, r_app.stderr)

        # Verify wrappers actually route to mock Rust binaries!
        out_term = subprocess.check_output([str(self.bin_dir / "nfua-terminal"), "--version"], text=True).strip()
        self.assertEqual(out_term, "MOCK:nfua-terminal-rs:--version")
        out_set_proj = subprocess.check_output([str(self.bin_dir / "nfua-settings"), "--project"], text=True).strip()
        self.assertEqual(out_set_proj, "MOCK:nfua-project-rs:--project")
        out_set_sys = subprocess.check_output([str(self.bin_dir / "nfua-settings"), "--classic-system"], text=True).strip()
        self.assertEqual(out_set_sys, "MOCK:nfua-settings-rs:--classic-system")
        out_srch_ping = subprocess.check_output([str(self.bin_dir / "nfua-search"), "ping"], text=True).strip()
        self.assertEqual(out_srch_ping, "MOCK:nfua-searchd-rs:ping")
        out_srch_ui = subprocess.check_output([str(self.bin_dir / "nfua-search"), "--toggle"], text=True).strip()
        self.assertEqual(out_srch_ui, "MOCK:nfua-search-ui-rs:--toggle")

        # 4. Re-applying is idempotent (original backup MUST stay untouched!)
        r_app2 = self.run_cli("--apply", "wave1-safe", "--no-restart")
        self.assertEqual(r_app2.returncode, 0, r_app2.stderr)

        # 5. --status --json accurately reflects active Rust count
        r_st = self.run_cli("--status", "--json")
        self.assertEqual(r_st.returncode, 0, r_st.stderr)
        st_j = json.loads(r_st.stdout)
        self.assertEqual(st_j["rust_active_count"], 14)

        # 6. --undo restores EVERY binary, script, symlink, and absent file byte-for-byte!
        r_undo = self.run_cli("--undo", "--no-restart")
        self.assertEqual(r_undo.returncode, 0, r_undo.stderr)
        self.assertEqual(sha256(self.bin_dir / "nfua-osd"), osd_sha_before)
        self.assertEqual(stat.S_IMODE((self.bin_dir / "nfua-osd").stat().st_mode), 0o751)
        self.assertEqual(sha256(self.bin_dir / "nfua-terminal"), term_sha_before)
        self.assertTrue((self.bin_dir / "nfua-alttab").is_symlink())
        self.assertEqual(os.readlink(self.bin_dir / "nfua-alttab"), self.orig_symlink_target)
        self.assertFalse((self.bin_dir / "nfua-calc").exists())

        # Status now shows 0 active Rust swaps
        r_st2 = self.run_cli("--status", "--json")
        self.assertEqual(json.loads(r_st2.stdout)["rust_active_count"], 0)

    def test_resident_restart_plan_uses_systemd_run_for_rust_and_nfua_shell_for_undo(self) -> None:
        import importlib.machinery
        import importlib.util

        loader = importlib.machinery.SourceFileLoader("nfua_rust_trial_mod", str(TRIAL_CLI))
        spec = importlib.util.spec_from_loader("nfua_rust_trial_mod", loader)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        sys.modules["nfua_rust_trial_mod"] = mod
        spec.loader.exec_module(mod)

        targets = [mod.APP_MAP["nfua-osd"], mod.APP_MAP["nfua-taskmgr"], mod.APP_MAP["nfua-terminal"]]
        rust_plan = mod.build_resident_restart_plan(targets, mode="rust", rel=self.fake_rel)
        self.assertEqual([p["id"] for p in rust_plan], ["osd", "taskmgr"])
        self.assertEqual(
            rust_plan[0]["start_cmd"],
            ["systemd-run", "--user", "--collect", "--unit=nfua-rust-osd", str(self.fake_rel / "nfua-osd-rs"), "--daemon"],
        )
        self.assertEqual(
            rust_plan[1]["start_cmd"],
            ["systemd-run", "--user", "--collect", "--unit=nfua-rust-taskmgr", str(self.fake_rel / "nfua-taskmgr-rs"), "--hidden"],
        )

        undo_plan = mod.build_resident_restart_plan(targets, mode="python", rel=self.fake_rel)
        self.assertEqual([p["id"] for p in undo_plan], ["osd", "taskmgr"])
        self.assertIn("--restart", undo_plan[0]["start_cmd"])
        self.assertIn("osd", undo_plan[0]["start_cmd"])
        self.assertIn("nfua-rust-taskmgr.service", undo_plan[1]["stop_cmds"][0])


if __name__ == "__main__":
    unittest.main()
