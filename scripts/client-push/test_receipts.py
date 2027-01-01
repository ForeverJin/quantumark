"""用本地调试二进制、临时数据库和模拟索引验证回执，不连接 CD2。"""

import http.client
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest

HERE = Path(__file__).resolve().parent
BIN = HERE.parents[1] / "target/debug" / ("quantumark.exe" if os.name == "nt" else "quantumark")


@unittest.skipUnless(BIN.is_file(), "先执行 cargo build --locked")
class ReceiptTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        bind = f"127.0.0.1:{self.port}"
        password = secrets.token_hex(24)
        env = dict(os.environ, QM_DATA_DIR=str(self.root / "data"), QM_BIND=bind,
                   QM_ADMIN_PASSWORD=password)
        proc = subprocess.Popen([BIN], env=env, stderr=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
        self.addCleanup(proc.wait, 10)
        self.addCleanup(proc.terminate)
        for _ in range(150):
            try:
                with socket.create_connection(("127.0.0.1", self.port), .2):
                    break
            except OSError:
                time.sleep(.1)
        res, login = self.call("POST", "/api/login", {"password": password})
        self.admin = {"Cookie": res.getheader("set-cookie").split(";")[0], "x-qm-csrf": login["csrf"]}
        self.db = sqlite3.connect(self.root / "data/quantumark.db")
        self.addCleanup(self.db.close)
        self.db.executescript("""
          INSERT INTO destinations VALUES(1,'test','clouddrive2','{}',NULL,0,0);
          INSERT INTO jobs VALUES(1,'test',0,'mirror',1,'/backup',NULL,NULL,
          '{"source":"/upload/family","delete_local":true,"inbound":{}}',NULL,0,0);
        """)
        self.url = f"http://{bind}/api/inbound/1/receipts"

    def call(self, method, path, data, headers=None, expected=200):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=15)
        try:
            conn.request(method, path, json.dumps(data).encode(),
                         {"Content-Type": "application/json", **(headers or {})})
            res = conn.getresponse()
            self.assertEqual(res.status, expected)
            body = res.read()
            return res, json.loads(body) if expected == 200 else None
        finally:
            conn.close()

    def run_client(self, ps):
        token = secrets.token_hex(32)
        key_path = "/api/inbound/1/devices/receipt"
        key = {"device": "pc", "token": token}
        self.call("PUT", key_path, key, expected=401)
        _, response = self.call("PUT", key_path, key, self.admin)
        self.assertEqual(response, {"ok": True})
        sealed, trusted = self.db.execute("SELECT secret,trusted FROM inbound_devices").fetchone()
        self.assertTrue(sealed.startswith("v1:") and token not in sealed)
        self.assertEqual(trusted, 0)
        config = self.root / "pc.qm-receipt.json"
        _, detail = self.call("GET", "/api/inbound/1", {}, self.admin)
        self.assertTrue(detail["devices"][0]["receipts_enabled"])
        self.assertNotIn(token, json.dumps(detail))
        config.write_text(json.dumps(dict(key, url=self.url, queue=detail["job"]["queue"])), encoding="utf8")
        src, dest, state = [self.root / d for d in ("src", "queue", "state")]
        src.mkdir()
        dest.mkdir()
        (src / "文件.txt").write_bytes(b"abc")
        if ps:
            cmd = ["pwsh", "-NoProfile", "-File", HERE / "qm_push.ps1", "-Source", src,
                   "-Dest", dest, "-Queue", "family", "-StateDir", state,
                   "-Client", "pc", "-ReceiptConfig", config]
        else:
            cmd = [sys.executable, "-B", HERE / "qm_push.py", "--src", src,
                   "--dest", dest, "--queue", "family", "--state-dir", state,
                   "--client", "pc", "--receipt-config", config]

        def push(code=0):
            result = subprocess.run(cmd, capture_output=True, timeout=30, env=dict(os.environ, PYTHONUTF8="1"))
            self.assertNotIn(token.encode(), result.stdout + result.stderr)
            self.assertEqual(result.returncode, code, (result.stdout + result.stderr).decode("utf8", "replace"))
            layouts = json.loads((state / "pc.json").read_bytes())["layouts"]
            return next(iter(layouts.values()))["文件.txt"]["receipt"]

        target = dest / "family/pc/src/文件.txt"
        self.assertEqual(push(), "pending")
        target.unlink()
        self.assertEqual(push(), "pending")
        self.assertEqual(target.read_bytes(), b"abc")
        ns = target.stat().st_mtime_ns
        target.unlink()
        rel = "pc/src/文件.txt"
        self.db.execute("INSERT INTO files VALUES(1,?,3,?,NULL,?,1)", (rel, ns, "/backup/" + rel))
        self.db.commit()
        self.assertEqual(push(), "confirmed")
        self.assertFalse(target.exists())
        auth = {"Authorization": "Bearer " + token}
        path = "/api/inbound/1/receipts"
        row = {"rel": "src/文件.txt", "size": 3, "mtime_ns": ns}
        req = {"device": "pc", "files": [row]}
        self.call("POST", path, req, self.admin, 401)
        self.call("POST", path, dict(req, device="other"), auth, 401)
        self.call("POST", path.replace("/1/", "/2/"), req, auth, 401)
        self.call("POST", path, dict(req, files=[dict(row, rel="../other/file")]), auth, 400)
        self.call("POST", path, dict(req, files=[row] * 257), auth, 400)
        changed = dict(req, files=[dict(row, mtime_ns=ns + 1)])
        self.assertEqual(self.call("POST", path, changed, auth)[1]["states"], ["pending"])
        self.db.execute("DELETE FROM files")
        self.db.execute("""INSERT INTO inbound_failures(job_id,rel,attempts,quarantined,last_size,
                         last_mtime_ns,first_failed_at,last_failed_at,last_error)
                         VALUES(1,?,3,1,3,?,1,1,'test')""", (rel, ns))
        self.db.commit()
        self.assertEqual(push(), "quarantined")
        self.assertFalse(target.exists())
        self.call("PUT", key_path, dict(key, token=None), self.admin)
        self.call("POST", path, req, auth, 401)
        push(1)
        self.assertFalse(target.exists())

    @unittest.skipUnless(sys.platform.startswith("linux"), "需要 Linux")
    def test_managed_transfer(self):
        from unittest.mock import patch
        self.db.execute("INSERT OR REPLACE INTO settings VALUES('inbound_source', ?)",
                        (json.dumps(dict(path="/upload", defaults={})),))
        self.db.commit()
        src = self.root / "src"
        dest = self.root / "share"
        src.mkdir()
        dest.mkdir()
        local = src / "资料.txt"
        local.write_bytes(b"abc")
        _, device = self.call("POST", "/api/devices", dict(
            name="pc", platform="linux", job=1, schedule="manual"), self.admin)
        url = "/api/devices/" + str(device["id"])
        self.call("POST", url, dict(op="save_folder", source=str(src), label="资料",
                                    schedule="", transfer=True), self.admin)
        token = secrets.token_hex(32)
        _, script = self.call("POST", url + "/install", dict(
            secret=token, mount=str(dest), roots=[str(src)]), self.admin)
        endpoint = f"http://127.0.0.1:{self.port}/api/device-sync/{device['id']}"
        pair = json.dumps([endpoint, token]).encode().hex()
        scope = dict(__name__="test", __file__=str(self.root / "device.py"))
        exec(compile(script["script"].replace("__PAIR__", pair), "device.py", "exec"), scope)
        scope["folder"] = self.root / "state"
        scope["folder"].mkdir()
        scope["runner"] = scope["folder"] / "runner"
        _, profile = self.call("GET", "/api/devices", {}, self.admin)
        fid = profile["items"][0]["folders"][0]["id"]

        def run():
            self.call("POST", url, dict(op="run", id=fid), self.admin)
            with patch("os.path.ismount", return_value=True):
                self.assertEqual(scope["locked_push"](), 0)

        run()
        queued, = dest.rglob("资料.txt")
        self.assertEqual(queued.read_bytes(), local.read_bytes())
        self.assertTrue(local.exists())
        rel = queued.relative_to(dest / "family").as_posix()
        self.db.execute("INSERT INTO files VALUES(1,?,3,1,?,?,1)",
                        (rel, "a9993e364706816aba3e25717850c26c9cd0d89d", "/backup/" + rel))
        self.db.commit()
        queued.unlink()
        run()
        self.assertFalse(local.exists())
        self.assertTrue(src.exists())
        _, profile = self.call("GET", "/api/devices", {}, self.admin)
        self.assertEqual(profile["items"][0]["folders"][0]["history"][0]["removed"], 1)

    def test_python(self):
        self.run_client(False)

    @unittest.skipUnless(os.name == "nt" and shutil.which("pwsh"), "需要 Windows PowerShell 7")
    def test_powershell(self):
        self.run_client(True)


if __name__ == "__main__":
    unittest.main()
