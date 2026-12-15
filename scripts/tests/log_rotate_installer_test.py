"""Disposable launchd contract tests for daily log rotation."""

import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import tempfile
import unittest


SOURCE = Path(__file__).resolve().parents[2]
LABEL = "com.augmentagent.log-rotate"


class LogRotateInstallerTest(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="log-rotate-")
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.repo = self.root / "checkout & <logs>"
        self.home = self.root / "home & <logs>"
        (self.repo / "scripts/lib").mkdir(parents=True)
        (self.repo / "target/release").mkdir(parents=True)
        self.home.mkdir()
        shutil.copy2(SOURCE / "scripts/lib/launchd-install.sh", self.repo / "scripts/lib")
        binary = self.repo / "target/release/augmentagent"
        binary.write_text("#!/bin/sh\nexit 0\n")
        binary.chmod(0o755)
        for action in ("install", "uninstall"):
            source = SOURCE / f"scripts/{action}-log-rotate.sh"
            if source.exists():
                shutil.copy2(source, self.repo / "scripts")
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for name, body in {
            "uname": "echo Darwin\n",
            "launchctl": 'printf "%s\\n" "$*" >> "$LAUNCHCTL_LOG"\n'
            'if [ "$1" = print ]; then [ -f "$LAUNCHCTL_LOADED" ]; exit; fi\n'
            'if [ "$1" = bootout ]; then rm -f "$LAUNCHCTL_LOADED"; exit; fi\n'
            'if [ "$1" = bootstrap ]; then touch "$LAUNCHCTL_LOADED"; exit; fi\n'
            'exit 0\n',
        }.items():
            path = self.bin / name
            path.write_text("#!/bin/sh\n" + body)
            path.chmod(0o755)
        self.env = {**os.environ, "HOME": str(self.home),
                    "PATH": f"{self.bin}:/usr/bin:/bin",
                    "LAUNCHCTL_LOG": str(self.root / "launchctl.log"),
                    "LAUNCHCTL_LOADED": str(self.root / "loaded")}

    def run_script(self, action):
        return subprocess.run(["bash", str(self.repo / f"scripts/{action}-log-rotate.sh")],
                              cwd=self.repo, env=self.env, text=True, capture_output=True)

    @property
    def plist(self):
        return self.home / "Library/LaunchAgents" / f"{LABEL}.plist"

    def test_install_writes_daily_log_rotate_agent(self):
        result = self.run_script("install")
        self.assertEqual(result.returncode, 0, result.stderr)
        before = self.plist.read_bytes()
        self.assertEqual(self.run_script("install").returncode, 0)
        self.assertEqual(self.plist.read_bytes(), before)
        self.assertEqual(list(self.plist.parent.glob("*.plist")), [self.plist])
        data = plistlib.loads(before)
        self.assertEqual(data["WorkingDirectory"], str(self.repo))
        self.assertEqual(data["ProgramArguments"],
                         [str(self.repo / "target/release/augmentagent"), "log-rotate"])
        self.assertEqual(data["StartCalendarInterval"], {"Hour": 3, "Minute": 0})
        self.assertEqual(data["EnvironmentVariables"]["HOME"], str(self.home))
        self.assertEqual(data["StandardErrorPath"],
                         str(self.home / "Library/Logs/augmentagent/log-rotate.log"))

    def test_uninstall_removes_agent(self):
        self.assertEqual(self.run_script("install").returncode, 0)
        self.assertTrue(self.plist.exists())
        result = self.run_script("uninstall")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.plist.exists())
        self.assertIn(f"bootout gui/{os.getuid()}/{LABEL}",
                      (self.root / "launchctl.log").read_text())


if __name__ == "__main__":
    unittest.main()
