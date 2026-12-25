"""临时实例验证开放 API。先 cargo build --locked，不访问 CD2 或实际共享。"""
import http.client
import json
import os
from pathlib import Path
import secrets
import socket
import sqlite3
import subprocess
import tempfile
import time
import unittest

BIN = Path(__file__).resolve().parents[1] / "target/debug/quantumark"


class OpenApi(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.source = self.root / "app"
        (self.source / "photos").mkdir(parents=True)
        (self.root / "inbox").mkdir()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        self.password = password = secrets.token_hex(16)
        env = dict(os.environ, QM_BIND=f"127.0.0.1:{self.port}", QM_ADMIN_PASSWORD=password,
                   QM_DATA_DIR=str(self.root / "data"), QM_INBOUND_DIR=str(self.root / "inbox"))
        # 只在隔离实例内替换通知命令，校验标准输入，不向外部发送消息。
        if self._testMethodName == "test_operations" and os.name == "posix":
            fake = self.root / "curl"
            fake.write_text("""#!/usr/bin/env python3
import json, sys
config = dict(line.rstrip().split(' = ', 1) for line in sys.stdin)
assert json.loads(config['url']).startswith('https://example.invalid/')
assert '通知测试' in json.loads(json.loads(config['data']))['text']
assert not any('example.invalid' in arg for arg in sys.argv)
sys.stdout.write('{}\\n200')
""", encoding="utf8")
            fake.chmod(0o700)
            env["PATH"] = str(self.root) + os.pathsep + env["PATH"]
        proc = subprocess.Popen([BIN], env=env, stderr=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
        self.addCleanup(proc.wait, 10)
        self.addCleanup(proc.terminate)
        for _ in range(150):
            try:
                with socket.create_connection(("127.0.0.1", self.port), .2):
                    break
            except OSError:
                time.sleep(.1)
        self.call("POST", "/api/login", {}, {"password": password})
        self.db = sqlite3.connect(self.root / "data/quantumark.db")
        self.addCleanup(self.db.close)
        self.call("POST", "/api/destinations", self.admin, dict(name="test", root="/backup",
                                                              address="http://127.0.0.1:1"))
        self.grant = dict(mode="local", root=str(self.source), device="nas", destination_id=1)

    def call(self, method, url, headers, body=None, status=200):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        try:
            conn.request(method, url, None if body is None else json.dumps(body).encode(),
                         {"Content-Type": "application/json", **headers})
            res = conn.getresponse()
            raw = res.read()
            self.assertEqual(status, res.status, (method, url))
            if status != 200:
                return
            result = json.loads(raw)
            if url == "/api/login":
                self.admin = {"Cookie": res.getheader("set-cookie").split(";")[0],
                              "x-qm-csrf": result["csrf"]}
            return result
        finally:
            conn.close()

    def key(self, grant=None, run=True):
        secret = secrets.token_hex(32)
        data = dict(name=secrets.token_hex(5), secret=secret, grant=grant or self.grant, can_run=run)
        result = self.call("POST", "/api/access-keys", self.admin, data)
        keys = self.call("GET", "/api/access-keys", self.admin)["items"]
        self.assertNotIn(secret, json.dumps([keys, result]))
        self.assertEqual(keys[0]["suffix"], secret[-4:])
        key = result["id"]
        encrypted, = self.db.execute("select secret from api_keys where id=?", (key,)).fetchone()
        self.assertTrue(encrypted.startswith("v1:") and secret not in encrypted)
        return key, {"Authorization": f"Bearer qm_{key}_{secret}"}

    def test_operations(self):
        previous = self.admin
        self.call("POST", "/api/login", {}, {"password": self.password})
        sessions = self.call("GET", "/api/sessions", self.admin)["items"]
        self.assertEqual([item["current"] for item in sessions], [True, False])
        self.assertNotIn("token", json.dumps(sessions))
        self.call("POST", "/api/sessions", self.admin)
        self.call("GET", "/api/jobs", previous, status=401)
        previous = self.admin
        self.call("POST", "/api/login", {}, {"password": self.password})
        self.call("POST", "/api/password", self.admin, dict(old=self.password, new=secrets.token_hex(16)))
        self.call("GET", "/api/jobs", previous, status=401)
        address = "https://example.invalid/" + secrets.token_hex(16)
        saved = self.call("PUT", "/api/alerts", self.admin, dict(days=5, kind="webhook", endpoint=address))
        self.assertNotIn(address, json.dumps(saved))
        self.assertEqual(saved["suffix"], address[-4:])
        sealed, = self.db.execute("SELECT secret FROM alerts").fetchone()
        self.assertTrue(sealed.startswith("v1:") and address not in sealed)
        if os.name == "posix":
            self.call("POST", "/api/alerts/test", self.admin)
            self.assertIn("已送达", self.call("GET", "/api/alerts", self.admin)["last"])
        self.call("PUT", "/api/alerts", self.admin, dict(days=5, kind="off"))
        self.assertEqual(self.db.execute("SELECT count(*) FROM alerts").fetchone()[0], 0)
        summary = self.call("GET", "/api/overview", self.admin)
        self.assertEqual(summary["health_days"], 5)
        self.assertEqual(len(summary["trend"]), 7)

    def test_preview_and_drill(self):
        _, auth = self.key()
        data = dict(name="素材", type="mirror", source="photos")
        (self.source / "photos" / "a.txt").write_bytes(b"demo")
        task = self.call("PUT", "/api/v1/tasks/assets", auth, data)
        job = "/api/jobs/" + str(task["id"])
        preview = self.call("POST", job + "/dry-run", self.admin)
        self.assertEqual(preview["added"]["count"], 1)
        self.assertEqual(preview["upload_bytes"], 4)
        self.assertEqual(self.db.execute("SELECT count(*) FROM files").fetchone()[0], 0)
        url = job + "/drill"
        self.call("POST", url, self.admin, {}, 400)
        with self.db:
            self.db.execute("INSERT INTO files(job_id,rel,size,mtime_ns,remote_path,updated_at) VALUES(?, 'a.txt',4,0,?,0)",
                            (task["id"], task["remote_dir"] + "/a.txt"))
        self.call("PUT", url, self.admin, dict(days=7))
        result = self.call("GET", url, self.admin)
        self.assertEqual((result["count"],result["bytes"],result["days"]), (1,4,7))
        self.call("PUT", url, self.admin, dict(days=0))
        self.assertIsNone(self.call("GET", url, self.admin)["next"])
        # 没有 CD2 凭据时演练必须失败，且不产生虚假的成功备份记录。
        self.call("POST", url, self.admin, {})
        for _ in range(100):
            result = self.call("GET", url, self.admin)
            if not result["active"]:
                break
            time.sleep(.05)
        self.assertIn("未通过",result["result"])
        self.assertEqual(self.db.execute("SELECT count(*) FROM runs").fetchone()[0], 0)

    def test_registration(self):
        key, auth = self.key()
        _, other = self.key()
        self.call("GET", "/api/v1/status", self.admin, status=401)
        self.call("GET", "/api/jobs", auth, status=401)
        self.call("POST", "/api/access-keys", {"Cookie": self.admin["Cookie"]}, {}, 403)
        self.assertTrue(self.call("GET", "/api/v1/status", auth)["ok"])
        data = dict(name="库存", type="archive", source="photos", keep=7)
        url = "/api/v1/tasks/inventory"
        task = self.call("PUT", url, auth, data)
        self.assertEqual(task["remote_dir"], f"/backup/nas/apps/{key}/inventory")
        self.assertEqual(task["id"], self.call("PUT", url, auth, dict(data, keep=3))["id"])
        self.call("POST", "/api/v1/tasks", auth, dict(data, external_id="inventory"), 409)
        self.assertEqual(len(self.call("GET", "/api/v1/tasks", auth)["items"]), 1)
        self.assertEqual(self.call("GET", "/api/v1/tasks", other)["items"], [])
        job = "/api/v1/tasks/" + str(task["id"])
        self.call("GET", job, other, status=404)
        self.call("POST", job + "/run", other, status=404)
        self.call("POST", job + "/disable", auth)
        self.call("POST", job + "/run", auth, status=409)
        self.call("POST", job + "/enable", auth)
        _, reader = self.key(dict(mode="task", job_id=task["id"]), False)
        self.assertEqual(self.call("GET", job, reader)["keep"], 3)
        self.call("POST", job + "/run", reader, status=403)
        self.call("POST", job + "/disable", reader, status=403)
        self.call("PUT", url, reader, data, 403)
        self.assertEqual(len(self.call("GET", "/api/v1/capacity", reader)["items"]), 1)
        # 临时目的地没有凭据，队列正常接收并报告失败，不会触及远端。
        handle = self.call("POST", job + "/run", auth)["run_id"]
        for _ in range(50):
            run = self.call("GET", "/api/v1/runs/" + handle, auth)
            if run["status"] == "failed":
                break
            time.sleep(.05)
        self.assertEqual(run["status"], "failed")
        self.call("GET", "/api/v1/runs/" + str(run["id"]), other, status=404)
        self.call("GET", "/api/v1/runs/" + handle, other, status=404)
        self.call("DELETE", f"/api/access-keys/{key}", self.admin)
        self.call("GET", job, auth, status=401)
        self.assertEqual(self.call("GET", job, reader)["id"], task["id"])

    def test_scope(self):
        _, auth = self.key(run=False)
        url = "/api/v1/tasks"
        body = dict(name="文档", type="mirror", source="photos")
        for path in ("../data", str(self.root / "data"), str(self.root / "app2"), "/etc", "/"):
            self.call("POST", url, auth, dict(body, source=path), 400)
        (self.source / "link").symlink_to(self.root / "data")
        self.call("POST", url, auth, dict(body, source="link"), 400)
        self.call("POST", url, auth, dict(body, remote_dir="/backup"), 422)
        self.call("POST", url, auth, dict(body, delete_local=True), 422)
        self.call("POST", url, auth, dict(body, type="mysql"), 400)
        self.call("POST", url, auth, dict(body, schedule="0 4 * * *"), 403)
        task = self.call("POST", url, auth, body)
        self.call("POST", url + f"/{task['id']}/run", auth, status=403)
        self.assertNotIn("source", task)
        self.call("POST", "/api/access-keys", self.admin,
                  dict(name="bad", secret=secrets.token_hex(32), grant=dict(self.grant, root=str(self.root))), 400)

    def test_device(self):
        _, auth = self.key(dict(mode="device", device="pc", destination_id=1))
        spec = dict(name="办公室", device="pc")
        self.call("POST", "/api/v1/devices", auth, dict(spec, device="other"), 403)
        task = self.call("POST", "/api/v1/devices", auth, spec)
        self.assertFalse((self.root / "inbox" / task["queue"]).exists())
        self.assertTrue(self.call("GET", "/api/jobs", self.admin)["items"][0]["waiting_for_push"])
        self.assertEqual(self.db.execute("select name,trusted from inbound_devices").fetchall(), [("pc", 0)])
        _, second = self.key(dict(mode="device", device="pc", destination_id=1))
        self.call("POST", "/api/v1/devices", second, dict(spec, name="重复"), 409)
        self.assertEqual(self.db.execute("select count(*) from jobs").fetchone()[0], 1)
        self.assertEqual(self.call("PUT", "/api/v1/tasks/pc", auth, dict(spec, type="inbound"))["id"], task["id"])
        body = dict(platform="linux", mount="/mnt/share", device="pc", sources=["/home/demo/docs"])
        self.call("POST", task["plan_url"], auth, dict(body, device="other"), 403)
        plan = self.call("POST", task["plan_url"], auth, body)
        self.assertIn("script", plan)
        self.assertNotIn("queue_source", plan)
        self.assertNotIn("/home/demo", self.db.execute("select options from jobs").fetchone()[0])
        self.call("PUT", f"/api/v1/devices/{task['id']}/receipt", auth,
                  dict(device="pc", token=secrets.token_hex(32)))
        self.assertEqual(self.db.execute("select trusted from inbound_devices").fetchone()[0], 0)

    def test_waiting_for_first_push(self):
        plan = self.call("POST", "/api/inbound", self.admin,
                         dict(name="多设备备份", destination_id=1, remote_dir="/backup"))
        for name in ("pc", "office"):
            self.call("POST", "/api/devices", self.admin,
                      dict(job=plan["id"], name=name, platform="windows", schedule=""))

        def check(expected):
            for endpoint, key in [("jobs", "items"), ("overview", "jobs"), ("inbound", "items")]:
                row = self.call("GET", "/api/" + endpoint, self.admin)[key][0]
                self.assertEqual(row["waiting_for_push"], expected, endpoint)

        queue = self.root / "inbox" / "多设备备份"
        check(True)
        self.assertFalse(queue.exists())
        queue.parent.rmdir()
        check(False)
        queue.mkdir(parents=True)
        check(True)
        (queue / "pc").mkdir()
        check(False)
        (queue / "pc").rmdir()
        queue.rmdir()
        self.db.execute("UPDATE inbound_devices SET last_seen_at=1 WHERE name='pc'")
        self.db.commit()
        check(False)

    def test_mac_shortcut_download(self):
        path = "/api/mac-shortcut"
        self.call("GET", path, {}, status=401)
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        self.addCleanup(conn.close)
        conn.request("GET", path, headers=self.admin)
        res = conn.getresponse()
        self.assertEqual(res.status, 200)
        self.assertEqual(res.headers.get_content_disposition(), "attachment")
        self.assertEqual(res.headers.get_filename(), "QuantumArk.shortcut")
        shortcut = Path(__file__).parent / "client-push" / "QuantumArk.shortcut"
        self.assertEqual(res.read(), shortcut.read_bytes())

    def test_dashboard_transfers(self):
        job = self.call("POST", "/api/inbound", self.admin,
                        dict(name="family", destination_id=1, remote_dir="/backup"))["id"]
        self.call("POST", "/api/devices", self.admin,
                  dict(name="pc", job=job, platform="windows", schedule="manual"))
        url = "/api/overview?transfers=true"
        self.call("GET", url, {}, status=401)
        def overview():
            for _ in range(80):
                row = self.call("GET", url, self.admin)["jobs"][0]
                if row["inbox"] is not None:
                    return row
                time.sleep(.05)
            self.fail("未取得中转统计")

        queue = self.root / "inbox" / "family"
        pc = queue / "pc"
        pc.mkdir(parents=True)
        (pc / "new").write_bytes(b"abc")
        for name in ["a.tmp", "a.PART", ".qm-delete", "a.qm-managed.py", ".qm-capacity-v1-1-321-2.tmp"]:
            (pc / name).touch()
        (pc / "link").symlink_to(pc / "new")
        (queue / "mac").mkdir()
        (queue / "mac" / "data").write_bytes(b"hi")
        self.db.execute("INSERT INTO files VALUES(?, 'pc/old', 12, 0, NULL, '/backup/pc/old', 1)", (job,))
        self.db.execute("UPDATE inbound_devices SET last_success_at=10 WHERE job_id=?", (job,))
        self.db.execute("INSERT INTO inbound_failures(job_id,rel,attempts,quarantined,last_size,last_mtime_ns,first_failed_at,last_failed_at,last_error) VALUES(?, 'pc/new', 3, 1, 3, ?, 1, 2, 'test')",
                        (job, (pc / "new").stat().st_mtime_ns))
        self.db.commit()
        row = overview()
        pending = row["inbox"]["devices"]
        self.assertEqual(pending["pc"], dict(files=1, bytes=3, failed=1, quarantined=1))
        self.assertEqual(pending["mac"]["bytes"], 2)
        self.assertEqual(row["devices"][0]["bytes"], 12)
        self.assertTrue(row["transfer"]["pc"]["uploaded_at"])
        self.assertTrue((pc / ".qm-delete").exists())
        self.assertNotIn("inbox", self.call("GET", "/api/overview", self.admin)["jobs"][0])
        queue.rename(self.root / "moved")
        self.db.execute("INSERT INTO runs(job_id, trigger, status, started_at) VALUES(?, 'manual','failed',1)", (job,))
        self.db.commit()
        self.assertTrue(overview()["inbox"]["unavailable"])

    def test_mac_manual(self):
        plan = self.call("POST", "/api/inbound", self.admin,
                         dict(name="family", destination_id=1, remote_dir="/backup"))
        did = self.call("POST", "/api/devices", self.admin,
                        dict(job=plan["id"], name="mac", platform="macos", schedule="manual"))["id"]
        url = f"/api/devices/{did}"
        sync = f"/api/device-sync/{did}"
        token = secrets.token_hex(32)
        auth = {"Authorization": "Bearer " + token}

        def post(op, **kw):
            return self.call("POST", url, self.admin, dict(op=op, **kw))

        def poll():
            return self.call("POST", sync, auth, dict(manual=True))

        for name, schedule in [("文稿 1", ""), ("照片", "0 4 * * *")]:
            post("save_folder", label=name, source="/Users/demo/" + name, schedule=schedule)
        spec = dict(secret=token, roots=["/Users/demo"])
        for mount in ["/vol3/docker", "smb://user:pass@nas/share", "smb://nas/share/../bad"]:
            self.call("POST", url + "/install", self.admin, dict(spec, mount=mount), 400)
        script = self.call("POST", url + "/install", self.admin,
                           dict(spec, mount="smb://nas/共享 1/投递"))["script"]
        compile(script, "mac.py", "exec")
        self.assertNotIn(token, script)
        self.assertEqual(script.count("__PAIR__"), 1)
        self.assertFalse(self.call("POST", sync, auth, {})["folders"])
        batch = poll()
        self.assertEqual(len(batch["folders"]), 2)
        first, second = [item["id"] for item in batch["folders"]]
        post("batch", ids=[first], action="pause")
        self.assertEqual([f["id"] for f in poll()["folders"]], [second])
        report = dict(id=second, bytes=30, files=4, ok=True, sent=1, sent_bytes=8)
        self.call("POST", sync, auth, dict(manual=True, revision=batch["revision"], results=[report]), 409)
        revision = poll()["revision"]
        self.call("POST", sync, auth, dict(manual=True, revision=revision,
                                           results=[dict(report, sent_bytes=31)]), 400)
        self.call("POST", sync, auth, dict(manual=True, revision=revision, results=[report]))
        row = self.call("GET", "/api/devices", self.admin)["items"][0]["folders"][1]["history"][0]
        self.assertEqual((row["bytes"], row["files"], row["sent_bytes"], row["sent"]), (30, 4, 8, 1))
        stats = self.call("GET", "/api/overview?transfers=true", self.admin)["jobs"][0]["transfer"]["mac"]
        self.assertEqual((stats["sent"], stats["sent_bytes"]), (1, 8))
        post("toggle")
        self.assertFalse(poll()["folders"])
        post("revoke")
        self.call("POST", sync, auth, dict(manual=True), 401)

    def test_managed_directories(self):
        """同一份脚本领取新增目录，超出授权范围的目录在客户端拦截。"""
        import sys
        plan = self.call("POST", "/api/inbound", self.admin,
                         dict(name="family", destination_id=1, remote_dir="/backup"))
        self.call("PUT", "/api/devices/default", self.admin, "manual")
        spec = dict(job=plan["id"], name="office", platform="linux", schedule="")
        did = self.call("POST", "/api/devices", self.admin, spec)["id"]
        self.call("POST", "/api/devices", self.admin, spec, 400)
        url = f"/api/devices/{did}"
        sync = f"/api/device-sync/{did}"

        def post(op, status=200, **kw):
            return self.call("POST", url, self.admin, dict(op=op, **kw), status)

        def folders():
            return self.call("GET", "/api/devices", self.admin)["items"][0]["folders"]

        first = self.source / "photos"
        (first / "demo").write_bytes(b"abc")
        folder = dict(label="照片", source=str(first), schedule="")
        post("save_folder", **folder)
        post("save_folder", 400, **dict(folder, source=str(self.source)))
        fid = folders()[0]["id"]
        token = secrets.token_hex(32)
        headers = {"Authorization": "Bearer " + token}
        install = dict(mount=str(self.root / "inbox"), roots=[str(self.source)], secret=token)
        script = self.call("POST", url + "/install", self.admin, install)["script"]
        self.assertNotIn(token, script)
        row = self.db.execute("SELECT config,secret FROM managed_devices").fetchone()
        self.assertTrue(all(s.startswith("v1:") for s in row))
        self.assertNotIn("photos", str(row))
        self.assertNotIn("photos", self.db.execute("SELECT options FROM jobs").fetchone()[0])
        self.call("POST", sync, self.admin, {}, 401)
        self.assertEqual(self.call("POST", sync, headers, {})["folders"], [])
        pair = json.dumps([f"http://127.0.0.1:{self.port}{sync}", token]).encode().hex()
        runner = self.root / ".local/share/quantumark" / f"quantumark-managed-{did}" / "device.qm-managed.py"
        runner.parent.mkdir(parents=True)
        runner.write_text(script.replace("__PAIR__", pair))

        def poll(expected=0):
            # 仅替换挂载点检查。使用真实 HTTP、推送脚本及隔离的普通目录。
            code = "import os,runpy,sys; os.path.ismount=lambda p:True; runpy.run_path(sys.argv.pop(),run_name='__main__')"
            proc = subprocess.run([sys.executable, "-c", code, runner], capture_output=True,
                                  env=dict(os.environ, HOME=str(self.root), XDG_STATE_HOME=str(self.root / "state")))
            self.assertEqual(proc.returncode, expected, proc.stderr.decode())

        post("run", id=fid)
        old = self.call("POST", sync, headers, {})
        self.assertEqual(old["folders"][0]["id"], fid)
        post("toggle")
        self.assertEqual(self.call("POST", sync, headers, {})["folders"], [])
        self.call("POST", sync, headers, dict(revision=old["revision"], results=[]), 409)
        post("toggle")
        poll()
        self.assertEqual(folders()[0]["bytes"], 3)
        dest = self.root / "inbox/family/office" / first.relative_to("/")
        self.assertEqual((dest / "demo").read_bytes(), b"abc")
        post("save_folder", id=fid, exclude=["demo"], **folder)
        post("run", id=fid)
        poll()
        self.assertEqual(folders()[0]["bytes"], 0)
        self.assertFalse((dest / ".qm-delete").exists())
        docs = self.source / "docs"
        docs.mkdir()
        (docs / "note").write_bytes(b"notes")
        post("save_folder", label="文档", source=str(docs), schedule="manual")
        ids = [f["id"] for f in folders()]
        for invalid in [[], [fid, fid], [fid, "missing"]]:
            post("batch", 400, ids=invalid, action="pause")
        self.assertTrue(all(f["enabled"] for f in folders()))
        post("batch", ids=ids, action={"schedule": "0 4 * * *"})
        post("batch", 400, ids=ids, action={"schedule": "invalid"})
        self.assertEqual([f["schedule"] for f in folders()], ["0 4 * * *"] * 2)
        post("batch", ids=ids, action={"schedule": ""})
        post("batch", ids=ids, action="run")
        self.assertEqual(len(self.call("POST", sync, headers, {})["folders"]), 2)
        post("batch", ids=[fid], action="pause")
        post("batch", 400, ids=ids, action="run")
        post("batch", ids=ids, action="enable")
        self.assertEqual([f["requested"] for f in folders()], [False, True])
        poll()
        self.assertEqual(folders()[1]["bytes"], 5)
        overview = self.call("GET", "/api/overview", self.admin)
        self.assertEqual(overview["jobs"][0]["devices"][0]["source"]["bytes"], 5)
        for denied in [self.root / "data", self.source / "link"]:
            if denied.name == "link":
                denied.symlink_to(self.root / "data")
            post("save_folder", label="未授权", source=str(denied), schedule="manual")
            blocked = folders()[-1]["id"]
            post("run", id=blocked)
            poll(1)
            self.assertFalse(folders()[-1]["ok"])
            post("remove_folder", id=blocked)
        post("remove_folder", id=fid)
        self.assertTrue((dest / "demo").exists())
        post("revoke")
        self.call("POST", sync, headers, {}, 401)
        post("remove")
        self.assertFalse(self.call("GET", "/api/devices", self.admin)["items"])
        self.assertEqual(self.db.execute("SELECT count(*) FROM jobs").fetchone()[0], 1)


if __name__ == "__main__":
    unittest.main()
