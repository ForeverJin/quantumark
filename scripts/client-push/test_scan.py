"""在临时目录验证扫描失败不会触发删除，不需要 SMB。"""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import qm_push


class ScanSafety(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.src = self.root / "src"
        self.dest = self.root / "queue"
        self.state = self.root / "state"
        self.base = self.dest / "pc" / "src"
        self.marker = self.base / ".qm-delete"
        self.manifest = self.state / "pc.json"
        self.file = self.src / "docs" / "a.txt"
        self.file.parent.mkdir(parents=True)
        self.file.write_bytes(b"abc")
        self.dest.mkdir()

    def check_failure(self, run):
        self.assertEqual(run(False), 0)
        before = self.manifest.read_bytes()
        self.marker.write_bytes(b'["old.txt"]')
        self.assertNotEqual(run(True), 0)
        self.assertEqual(self.manifest.read_bytes(), before)
        self.assertEqual(self.marker.read_bytes(), b'["old.txt"]')
        self.assertEqual((self.base / "docs/a.txt").read_bytes(), b"abc")
        # 恢复正常扫描后，真实删除仍应生效。
        self.file.unlink()
        self.assertEqual(run(False), 0)
        self.assertTrue(list(self.base.parent.glob(".qm-capacity-v1-*-0-0.tmp")))
        self.assertEqual(set(json.loads(self.marker.read_bytes())), {"old.txt", "docs/a.txt"})

    def test_capacity_batch(self):
        extra = self.root / "other"
        extra.mkdir()
        (extra / "file").write_bytes(b"12345")
        (extra / "skip.tmp").write_bytes(b"tmp")
        batch = self.root / "batch"
        device = self.dest / "family" / "pc"

        def push(src, *flags):
            cmd = [sys.executable, str(Path(qm_push.__file__)), "--src", str(src),
                   "--dest", str(self.dest), "--queue", "family", "--client", "pc",
                   "--state-dir", str(self.state), "--capacity-batch", str(batch),
                   "--capacity-count", "2", *flags]
            return subprocess.run(cmd, capture_output=True).returncode

        for _ in range(2):  # 下一次没有新增文件，也应报告完整容量
            self.assertEqual(push(self.src), 0)
            self.assertFalse(list(device.glob(".qm-capacity*")))
            self.assertEqual(push(extra), 0)
            marker, = device.glob(".qm-capacity*")
            self.assertRegex(marker.name, r"^\.qm-capacity-v1-\d+-8-2\.tmp$")
            self.assertEqual(marker.stat().st_size, 0)
            marker.unlink()
            batch.unlink()

        self.assertEqual(push(self.src, "--dry-run"), 0)
        self.assertFalse(batch.exists())
        self.assertNotEqual(push(self.root / "absent"), 0)
        self.assertEqual(push(extra), 0)
        self.assertFalse(list(device.glob(".qm-capacity*")))

    def test_python(self):
        scan = os.scandir

        def denied(path):
            if Path(path) == self.file.parent:
                raise PermissionError("模拟子目录不可读")
            return scan(path)

        def run(fault):
            args = ["qm_push.py", "--src", str(self.src), "--dest", str(self.dest),
                    "--client", "pc", "--state-dir", str(self.state)]
            with patch.object(sys, "argv", args), patch.object(os, "scandir", denied if fault else scan):
                try:
                    return qm_push.main()
                except SystemExit as exc:
                    return exc.code

        self.check_failure(run)

    @unittest.skipUnless(os.name == "nt" and shutil.which("pwsh"), "需要 Windows PowerShell 7")
    def test_powershell_sent(self):
        # 在同一进程中读取客户端返回给设备脚本的扫描量和实际投递量。
        wrapper = self.root / "batch.ps1"
        wrapper.write_text("""
param($ClientScript, $Src, $Dest, $StateDir, $Report)
$batch = @{ Remaining = 2; Bytes = 0L; Files = 0L }
& $ClientScript -Source $Src -Dest $Dest -Client pc -StateDir $StateDir -CapacityBatch $batch
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$batch | ConvertTo-Json | Set-Content -LiteralPath $Report -Encoding UTF8
""", encoding="utf-8-sig")
        script = Path(__file__).with_name("qm_push.ps1")
        report = self.root / "batch.json"
        for sent, sent_bytes in [(1, 3), (0, 0)]:
            subprocess.run(["pwsh", "-NoProfile", "-File", wrapper, script,
                            self.src, self.dest, self.state, report], check=True)
            batch = json.loads(report.read_text(encoding="utf-8-sig"))
            self.assertEqual((batch["Files"], batch["Bytes"]), (1, 3))
            self.assertEqual((batch["Sent"], batch["SentBytes"]), (sent, sent_bytes))

    @unittest.skipUnless(os.name == "nt" and shutil.which("pwsh"), "需要 Windows PowerShell 7")
    def test_powershell(self):
        script = Path(__file__).with_name("qm_push.ps1")
        # 仅在临时副本中模拟枚举异常，避免依赖测试账户的 ACL。
        source = script.read_text(encoding="utf-8-sig")
        point = "$entries = [System.IO.DirectoryInfo]"
        self.assertIn(point, source)
        broken = self.root / "fault.ps1"
        broken.write_text(source.replace(point, 'if ($dir.EndsWith("docs")) { throw "拒绝访问" }\n' + point),
                          encoding="utf-8-sig")

        def run(fault):
            return subprocess.run(["pwsh", "-NoProfile", "-File", broken if fault else script,
                                   "-Source", self.src, "-Dest", self.dest, "-Client", "pc",
                                   "-StateDir", self.state]).returncode

        self.check_failure(run)


if __name__ == "__main__":
    unittest.main()
