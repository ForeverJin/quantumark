"""Offline tests for the Mac runner. Never mount a volume or touch the login keychain."""
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock


class MacShare(unittest.TestCase):
    def setUp(self):
        self.scope = dict(Path=Path, subprocess=Mock(), config=dict(
            smb=dict(host="nas", share="中文 共享"), suffix="/中转"))
        script = Path(__file__).with_name("mac_shortcut.py.in").read_text()
        exec(compile(script, "mac_shortcut.py.in", "exec"), self.scope)

    def test_identity_and_suffix(self):
        self.scope["subprocess"].check_output.return_value = (
            "//user@other/中文%20共享 on /Volumes/中文 共享 (smbfs, mounted by user)\n"
            "//user@nas/other on /Volumes/中文 共享-1 (smbfs, mounted by user)\n"
            "//user@NAS/中文%20共享 on /Volumes/中文 共享-2 (smbfs, mounted by user)\n")
        self.assertEqual(self.scope["mounted_target"](), Path("/Volumes/中文 共享-2/中转"))

    def test_no_local_fallback(self):
        self.scope["subprocess"].check_output.return_value = ""
        self.scope["apple"] = Mock()
        with self.assertRaises(RuntimeError):
            self.scope["mac_mount"](False)
        self.scope["apple"].assert_not_called()
        args = self.scope["subprocess"].run.call_args.args[0]
        self.assertIn("NoUI", args[-2])
        self.assertTrue(args[-1].startswith("smb://nas/"))
        with self.assertRaises(RuntimeError):
            self.scope["verify_mount"](Path("/Volumes/中文 共享"))

    def test_multiple(self):
        self.scope["apple"] = Mock(return_value="甲\n乙")
        self.assertEqual(self.scope["choose"]("目录", ["甲", "乙"], True), ["甲", "乙"])
        self.assertIn("multiple selections allowed", self.scope["apple"].call_args.args[0])

    @unittest.skipUnless(sys.platform == "darwin", "需要 macOS")
    def test_named_agent(self):
        with tempfile.TemporaryDirectory(prefix="中文 ' $ ") as directory:
            folder = Path(directory)
            runner = folder / "device.qm-managed.py"
            runner.write_text("import sys; print(sys.flags.isolated, *sys.argv[1:])")
            self.scope.update(folder=folder, runner=runner, name="test", sys=sys,
                              os=os, tempfile=tempfile, plistlib=plistlib)
            schedule = self.scope["mac_schedule"]
            path = folder / "test.plist"
            launcher = folder / "QuantumArk 备份"
            schedule(path, "gui/test", 5, False)
            job = plistlib.loads(path.read_bytes())
            self.assertEqual(job["ProgramArguments"], [str(launcher)])
            self.assertEqual(len(job["StartCalendarInterval"]), 12)
            self.assertEqual(subprocess.check_output([launcher], text=True).strip(), "1 --poll")
            schedule(path, "gui/test", 5, True)
            self.assertFalse(path.exists())
            self.assertFalse(launcher.exists())
