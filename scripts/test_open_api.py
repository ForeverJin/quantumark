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
        env["QM_SMB_SHARE"] = (r"\\192.168.8.114\docker (存储空间3)\quantumark-inbox"
                               if self._testMethodName == "test_mcp_windows_pairing" else "")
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

    def test_mcp_cloud(self):
        roots = ["/backup/电影", "/backup/照片"]
        grant = dict(mode="managed", device_ids=[], cloud=dict(destination_id=1, roots=roots))
        for bad in [[], ["/backup2"], ["/backup/a/../b"], ["/backup/quantumark"]]:
            self.call("POST", "/api/access-keys", self.admin, dict(name="bad", secret=secrets.token_hex(32),
                      grant=dict(grant, cloud=dict(destination_id=1, roots=bad))), 400)
        for extra in [dict(can_run=True), dict(grant=dict(grant, permissions=["backup"]))]:
            data = dict(name="bad", secret=secrets.token_hex(32), grant=grant)
            self.call("POST", "/api/access-keys", self.admin, {**data, **extra}, 400)
        kid, auth = self.key(grant, False)
        self.call("GET", "/api/v1/status", auth, status=403)
        msg = dict(jsonrpc="2.0", id=1, method="tools/list")
        tools = self.call("POST", "/mcp", auth, msg)["result"]["tools"]
        self.assertEqual([t["name"] for t in tools], ["list_remote_files"])
        self.assertTrue(tools[0]["annotations"]["readOnlyHint"])

        def browse(name="list_remote_files", **args):
            query = dict(msg, method="tools/call", params=dict(name=name, arguments=args))
            return self.call("POST", "/mcp", auth, query)["result"]

        self.assertEqual(sorted(roots), browse()["structuredContent"]["roots"])
        for path in ["/backup", "/backup/电影2", "/backup/电影/../其他", "/backup/电影//a",
                     "/backup/电影/.", "/backup/电影/a\\b", "/backup/电影/ x", "电影"]:
            self.assertIn("403", browse(path=path)["content"][0]["text"])
        for args in [dict(page=1), dict(page=0, path=roots[0]), dict(path=roots[0], recursive=True)]:
            self.assertIn("400", browse(**args)["content"][0]["text"])
        for name in ["run_backup", "list_devices", "add_backup_folder"]:
            self.assertTrue(browse(name)["isError"])
        # 未配置凭据，许可范围内的目录通过鉴权后应安全报错。
        self.assertIn("502", browse(path=roots[0]+"/新片")["content"][0]["text"])
        self.call("PUT", "/api/destinations/1", self.admin,
                  dict(name="test", root="/other", address="http://127.0.0.1:1"))
        self.assertIn("403", browse()["content"][0]["text"])
        self.call("DELETE", f"/api/access-keys/{kid}", self.admin)
        self.call("POST", "/mcp", auth, msg, 401)

    def test_mcp_cloud_download(self):
        scope = dict(destination_id=1, roots=["/backup/电影"])
        grant = dict(mode="managed", device_ids=[], cloud=scope)
        _, browse = self.key(grant, False)
        _, auth = self.key(dict(grant, cloud=dict(scope, download=True)), False)
        msg = dict(jsonrpc="2.0", id=1, method="tools/list")
        tools = self.call("POST", "/mcp", auth, msg)["result"]["tools"]
        self.assertEqual([t["name"] for t in tools], ["list_remote_files", "download_remote_file"])
        self.assertEqual(set(tools[1]["inputSchema"]["required"]), {"path", "fingerprint"})

        def download(headers, path, fingerprint="a"*64, **extra):
            args = dict(path=path, fingerprint=fingerprint, **extra)
            query = dict(msg, method="tools/call", params=dict(name="download_remote_file", arguments=args))
            result = self.call("POST", "/mcp", headers, query)["result"]
            self.assertTrue(result["isError"])
            return result["content"][0]["text"]

        path = "/backup/电影/示例.mp4"
        self.assertIn("403", download(browse, path))
        for bad in ["/backup/电影", "/backup/电影2/a", "/backup/电影/../a", "/backup/电影//a",
                    "/backup/电影/a.bmpart", "/backup/电影/a\\b", "/backup/quantumark/config/a"]:
            self.assertIn("403", download(auth, bad))
        self.assertIn("400", download(auth, path, "x"*64))
        self.assertIn("400", download(auth, path, directory="D:/"))
        self.assertIn("502", download(auth, path))
        body = dict(secret="b"*64, path=path, size=1, sha1="a"*40)
        for headers in [{}, auth, self.admin, {"Origin": "https://example.org"}]:
            self.call("POST", "/api/cloud-download", headers, body, 403)

    def test_mcp_cloud_upload(self):
        import hashlib
        scope = dict(destination_id=1, roots=[], upload_roots=["/backup/视频"])
        grant = dict(mode="managed", device_ids=[], cloud=scope)
        for bad in [dict(upload_roots=["/backup/quantumark"]), dict(upload_roots=["/other"]),
                    dict(roots=["/backup"], upload_roots=[], overwrite=True), dict(download=True)]:
            self.call("POST", "/api/access-keys", self.admin,
                      dict(name="bad", secret=secrets.token_hex(32), grant=dict(grant, cloud=dict(scope, **bad))), 400)
        kid, auth = self.key(grant, False)
        _, other = self.key(grant, False)
        _, read = self.key(dict(grant, cloud=dict(destination_id=1, roots=["/backup"], download=True)), False)
        msg = dict(jsonrpc="2.0", id=1, method="tools/list")
        tools = self.call("POST", "/mcp", auth, msg)["result"]["tools"]
        self.assertEqual([t["name"] for t in tools], ["upload_remote_file", "get_upload_status"])
        self.assertNotIn("overwrite", tools[0]["inputSchema"]["properties"])
        secret = secrets.token_hex(32)
        fingerprint = hashlib.sha256(("upload:" + secret).encode()).hexdigest()

        def tool(headers=auth, name="upload_remote_file", error=False, **args):
            query = dict(msg, method="tools/call", params=dict(name=name, arguments=dict(fingerprint=fingerprint, **args)))
            result = self.call("POST", "/mcp", headers, query)["result"]
            self.assertEqual(result["isError"], error)
            self.assertNotIn(secret, json.dumps(result))
            return result.get("structuredContent")

        path = "/backup/视频/测试"
        tool(read, path=path, error=True)
        tool(path=path, overwrite=True, error=True)
        for bad in ("/backup/视频2/x", "/backup/视频/../x", "/backup/视频", "/backup/视频/.a.bmpart"):
            tool(path=bad, error=True)
        headers = {"Authorization": "Bearer " + secret}
        url = "/api/cloud-upload/plan"
        item = dict(relative="a", size=3, sha1="a"*40)
        body = dict(path=path, folder=True, overwrite=False, last=True, files=[item])
        self.assertEqual(self.call("POST", url, headers, body)["state"], "pending")
        self.assertEqual(tool(path=path, folder=True)["state"], "awaiting_upload")
        tool(path=path, folder=True, error=True)
        tool(other, name="get_upload_status", error=True)
        self.assertEqual(tool(name="get_upload_status")["state"], "waiting")
        self.call("POST", url, dict(headers, Origin="https://example.org"), body, 403)
        for bad in [dict(path=path+"2"), dict(overwrite=True), dict(folder=False),
                    dict(files=[dict(item, relative="../x")]), dict(files=[dict(item, relative="/x")])]:
            self.call("POST", url, headers, dict(body, **bad), 403)
        self.call("POST", "/api/cloud-upload/data", headers, {}, 409)
        self.call("DELETE", f"/api/access-keys/{kid}", self.admin)
        self.call("POST", url, headers, body, 403)
        self.call("POST", url, headers, body, 409)

    def test_mcp_windows_pairing(self):
        import hashlib
        import re
        job = self.call("POST", "/api/inbound", self.admin,
                        dict(name="授权测试", destination_id=1, remote_dir="/backup"))["id"]
        did, mac, other = [self.call("POST", "/api/devices", self.admin,
                           dict(job=job, name=name, platform=os_name, schedule="manual"))["id"]
                           for name, os_name in [("pc", "windows"), ("mac", "macos"), ("pc2", "windows")]]
        grant = dict(mode="managed", device_ids=[did, mac])
        kid, pair = self.key(dict(grant, permissions=["pair"]), run=False)
        _, basic = self.key(dict(grant, permissions=["backup", "transfer"]))
        folders = f"/api/v1/managed-devices/{did}/folders"
        fid = self.call("POST", folders, basic, dict(label="项目", source=r"D:\Work\项目"))["id"]
        url = f"/api/windows-pair/{did}"
        sync = f"/api/device-sync/{did}"
        secret = secrets.token_hex(32)
        def digest(value):
            return hashlib.sha256(value.encode()).hexdigest()
        args = dict(device_id=did, mount=r"\\nas\docker (存储空间3)\quantumark-inbox",
                    roots=[r"D:\Work"], fingerprint=digest(secret))

        def heartbeat():
            query = dict(jsonrpc="2.0", id=3, method="tools/call",
                         params=dict(name="get_device", arguments=dict(device_id=did)))
            item = self.call("POST", "/mcp", pair, query)["result"]["structuredContent"]
            return item["last_seen"], item["online"], item["awaiting_first_poll"]

        def approve(headers=pair, error=False, **override):
            msg = dict(jsonrpc="2.0", id=1, method="tools/call", params=dict(
                name="authorize_smb_backup", arguments={**args, **override}))
            result = self.call("POST", "/mcp", headers, msg)["result"]
            self.assertEqual(result["isError"], error)
            self.assertNotIn(secret, json.dumps(result))
            if not error:
                self.assertEqual(result["structuredContent"]["state"], "awaiting_download")
                self.assertEqual(result["structuredContent"]["queue"], "授权测试")

        for headers, allowed in [(basic, False), (pair, True)]:
            msg = dict(jsonrpc="2.0", id=1, method="tools/list")
            tools = self.call("POST", "/mcp", headers, msg)["result"]["tools"]
            by_name = {t["name"]: t for t in tools}
            self.assertEqual("authorize_smb_backup" in by_name, allowed)
            self.assertIn("授权 SMB 与备份范围", by_name["get_device"]["description"])
            self.assertNotIn("authorize_smb_backup", by_name["list_devices"]["description"])
            query = dict(jsonrpc="2.0", id=2, method="tools/call",
                         params=dict(name="list_devices", arguments={}))
            result = self.call("POST", "/mcp", headers, query)["result"]["structuredContent"]
            self.assertEqual(result["mcp"]["called_tool"], "list_devices")
            self.assertEqual(result["mcp"]["server_tools"], list(by_name))
            pc = next(d for d in result["items"] if d["id"] == did)
            self.assertEqual("smb_share" in pc, allowed)
            if allowed:
                self.assertEqual(pc["smb_share"], r"\\192.168.8.114\docker (存储空间3)\quantumark-inbox")
            self.assertNotIn("smb_share", next(d for d in result["items"] if d["id"] == mac))
            self.assertNotIn("state", result)
            query["params"]["arguments"] = args
            wrong = self.call("POST", "/mcp", headers, query)["result"]
            self.assertTrue(wrong["isError"])
            self.assertIn("未执行授权", wrong["content"][0]["text"])
            self.assertNotIn(args["fingerprint"], json.dumps(wrong))
            if allowed:
                schema = by_name["authorize_smb_backup"]["inputSchema"]
                self.assertEqual(set(schema["required"]), {"device_id", "fingerprint", "mount", "roots"})
            else:
                self.assertIn("缺少 pair 权限", by_name["list_devices"]["description"])
        approve(basic, error=True)
        for invalid in (dict(device_id=mac), dict(device_id=other), dict(mount="local"),
                        dict(mount=r"\\nas\docker (存储空间3)"), dict(mount=args["mount"] + "\\授权测试"),
                        dict(mount=r"\\u@nas\share"), dict(roots=[r"D:\Else"]),
                        dict(roots=[]), dict(roots=["D:\\"]), dict(fingerprint="bad"), dict(secret="invalid")):
            approve(error=True, **invalid)
        approve()
        self.assertIsNone(self.db.execute("SELECT secret FROM managed_devices WHERE id=?", (did,)).fetchone()[0])
        self.call("POST", url, {}, dict(secret=secrets.token_hex(32)), 403)
        self.call("POST", url, {"Origin":"https://invalid.example"}, dict(secret=secret), 403)
        self.call("POST", f"/api/windows-pair/{other}", {}, dict(secret=secret), 403)
        script = self.call("POST", url, {}, dict(secret=secret))["script"]
        self.assertNotIn(secret, script)
        self.assertIn("__PAIR__", script)
        cfg = json.loads(bytes.fromhex(re.search(r"\$hex = '([0-9a-f]+)'", script)[1]))
        self.assertEqual(cfg["mount"], args["mount"])
        self.assertEqual(cfg["roots"], ["D/Work"])
        self.call("POST", url, {}, dict(secret=secret), 403)
        old = {"Authorization":"Bearer "+secret}
        self.assertEqual(heartbeat(), (None, False, True))
        self.call("POST", sync, old, {})
        self.assertEqual(heartbeat()[1:], (True, False))
        new = secrets.token_hex(32)
        args["fingerprint"] = digest(new)
        approve(error=True)
        approve(replace=True)
        self.call("POST", sync, old, {})
        previous = int(time.time()) - 40
        self.db.execute("UPDATE managed_devices SET seen=? WHERE id=?", (previous, did))
        self.db.commit()
        self.assertEqual(heartbeat(), (previous, True, False))
        self.call("POST", url, {}, dict(secret=new))
        self.call("POST", sync, old, {}, 401)
        self.assertEqual(heartbeat(), (previous, True, True))
        self.db.execute("UPDATE managed_devices SET seen=1 WHERE id=?", (did,))
        self.db.commit()
        self.assertEqual(heartbeat(), (1, False, True))
        self.call("POST", sync, {"Authorization":"Bearer "+new}, {})
        seen, online, waiting = heartbeat()
        self.assertGreater(seen, previous)
        self.assertTrue(online and not waiting)
        pending = secrets.token_hex(32)
        approve(replace=True, fingerprint=digest(pending))
        self.call("DELETE", f"/api/access-keys/{kid}", self.admin)
        self.call("POST", url, {}, dict(secret=pending), 403)
        _, pair = self.key(dict(grant, permissions=["pair"]), run=False)
        approve(pair, replace=True, fingerprint=digest(pending))
        self.call("PUT", folders + "/" + fid, basic, dict(transfer=True))
        self.call("POST", url, {}, dict(secret=pending), 403)
        approve(pair, replace=True, error=True)
        self.call("POST", f"/api/devices/{did}", self.admin, dict(op="revoke"))
        self.assertEqual(heartbeat(), (None, False, False))

    def test_windows_mcp(self):
        job = self.call("POST", "/api/inbound", self.admin,
                        dict(name="测试计划", destination_id=1, remote_dir="/backup"))["id"]
        did = self.call("POST", "/api/devices", self.admin,
                        dict(job=job, name="work", platform="windows", schedule="manual"))["id"]
        grant = dict(mode="managed", device_ids=[did])
        kid, auth = self.key(dict(grant, permissions=["backup", "schedule", "history", "transfer"]))
        _, read = self.key(grant, run=False)
        _, legacy = self.key()

        def rpc(method, headers=auth, status=200, **params):
            return self.call("POST", "/mcp", headers,
                             dict(jsonrpc="2.0", id=1, method=method, params=params), status)

        def tool(name, headers=auth, error=False, **args):
            r = rpc("tools/call", headers, name=name, arguments=args)["result"]
            self.assertEqual(r["isError"], error, name)
            return r.get("structuredContent")

        rpc("initialize", self.admin, 401)
        rpc("tools/list", legacy, 403)
        rpc("tools/list", dict(auth, Origin="https://example.invalid"), 403)
        rpc("ping", {**auth, "MCP-Protocol-Version": "bad"}, 400)
        self.assertEqual(rpc("initialize", protocolVersion="2025-06-18")["result"]["protocolVersion"], "2025-06-18")
        self.call("POST", "/mcp", auth, dict(jsonrpc="2.0", method="notifications/initialized"), 202)
        self.assertEqual(rpc("unknown")["error"]["code"], -32601)
        self.assertEqual(len(rpc("tools/list", read)["result"]["tools"]), 4)
        tool("list_remote_files", read, error=True)
        _, both = self.key(dict(grant, cloud=dict(destination_id=1, roots=["/backup/照片"])), False)
        self.assertEqual(tool("list_remote_files", both)["roots"], ["/backup/照片"])
        self.assertEqual(tool("list_devices", both)["items"][0]["id"], did)
        self.assertEqual(tool("list_devices")["items"][0]["id"], did)
        tool("get_device", device_id=did+1, error=True)
        body = dict(device_id=did, label="项目", source=r"D:\Work\Projects", schedule="0 2 * * *")
        tool("add_backup_folder", read, error=True, **body)
        tool("add_backup_folder", error=True, transfer=True, **body)
        self.call("POST", "/mcp", auth, dict(jsonrpc="2.0", method="tools/call",
                  params=dict(name="add_backup_folder", arguments=body)), 202)
        self.assertEqual(tool("list_folders", device_id=did)["items"], [])
        fid = tool("add_backup_folder", **body)["id"]
        tool("add_backup_folder", error=True, **body)
        ids = dict(device_id=did, folder_id=fid)
        state = tool("get_backup_status", **ids)
        self.assertFalse(state["transfer"])
        self.assertEqual(state["effective_schedule"], body["schedule"])
        tool("update_schedule", schedule="manual", **ids)
        tool("pause_backup", **ids)
        tool("enable_backup", **ids)
        tool("run_backup", error=True, **ids)
        self.assertEqual(tool("get_backup_history", **ids)["items"], [])
        self.call("POST", f"/api/devices/{did}/install", self.admin,
                  dict(secret=secrets.token_hex(32), roots=[r"D:\Work"], mount=r"\\nas\share"))
        self.assertEqual(tool("run_backup", **ids)["push_state"], "requested")
        self.call("PUT", f"/api/v1/managed-devices/{did}/folders/{fid}", auth, dict(transfer=True))
        tool("run_backup", error=True, **ids)
        tool("update_schedule", error=True, schedule="*/5 * * * *", **ids)
        self.call("DELETE", f"/api/access-keys/{kid}", self.admin)
        rpc("tools/list", auth, 401)

    def test_managed_agent(self):
        job = self.call("POST", "/api/inbound", self.admin,
                        dict(name="共享计划", destination_id=1, remote_dir="/backup"))["id"]
        ids = [self.call("POST", "/api/devices", self.admin,
                         dict(job=job, name=n, platform="macos", schedule="*/15 * * * *"))["id"]
               for n in ("mac", "other")]
        grant = dict(mode="managed", device_ids=ids[:1])
        _, read = self.key(grant, run=False)
        _, legacy = self.key()
        _, basic = self.key(dict(grant, permissions=["backup", "schedule", "remove"]))
        kid, full = self.key(dict(grant, permissions=["backup", "transfer", "history", "schedule", "remove", "upload"]))
        base = "/api/v1/managed-devices"
        folders = base + f"/{ids[0]}/folders"
        plan = f"/api/v1/tasks/{job}"
        self.call("GET", base, legacy, status=403)
        self.call("GET", base + f"/{ids[1]}", full, status=404)
        self.call("POST", plan + "/run", basic, status=403)
        self.call("POST", plan + "/disable", full, status=403)
        self.call("POST", "/api/v1/tasks", full, dict(name="非法注册"), 403)
        self.assertEqual(self.call("GET", plan, full)["id"], job)
        self.assertEqual([d["name"] for d in self.call("GET", base, read)["items"]], ["mac"])
        self.call("POST", "/api/access-keys", self.admin, dict(
            name="bad", secret=secrets.token_hex(32), grant=dict(grant, device_ids=[999])), 400)
        self.call("GET", "/api/v1/openapi.json", self.admin, status=401)
        for key in (read, basic, full, legacy):
            caps = self.call("GET", "/api/v1/capabilities", key)
            spec = self.call("GET", "/api/v1/openapi.json", key)["paths"]
            self.assertEqual(spec, self.call("GET", "/api/v1/docs", key)["paths"])
            self.assertEqual({(r["method"], r["path"]) for r in caps["operations"]},
                             {(method.upper(), p) for p, route in spec.items() for method in route})
            self.assertEqual("/managed-devices" in spec, key != legacy)
            if key == read:
                self.assertTrue(all(r["method"] == "GET" for r in caps["operations"]))
                self.assertNotIn("/managed-devices/{id}/folders/{fid}/history", spec)
                self.assertEqual(caps["task_ids"], [])
            if key == basic:
                schema = spec["/managed-devices/{id}/folders"]["post"]["requestBody"]["content"]["application/json"]["schema"]
                self.assertEqual(schema["properties"]["transfer"]["enum"], [False])

        body = dict(label="下载", source="/Users/test/Downloads", transfer=True)
        self.call("POST", folders, read, body, 403)
        self.call("POST", folders, basic, body, 403)
        fid = self.call("POST", folders, basic, dict(body, transfer=False))["id"]
        url = folders + "/" + fid
        self.assertEqual(self.call("GET", url + "/status", read)["effective_schedule"], "manual")
        self.call("PUT", url, basic, dict(transfer=True), 403)
        self.call("PUT", url, full, dict(source="/Users/other"), 400)
        self.call("PUT", url, full, dict(schedule="invalid"), 400)
        self.assertTrue(self.call("PUT", url, full, dict(transfer=True, schedule=""))["requires_install"])
        self.call("GET", url + "/history", basic, status=403)
        self.assertEqual(self.call("GET", url + "/history", full)["items"], [])
        self.call("POST", url + "/disable", full)
        self.assertEqual(self.call("GET", url + "/status", read)["push_state"], "paused")
        self.call("POST", url + "/enable", basic, status=403)
        self.call("POST", url + "/enable", full)
        self.call("PUT", url, basic, dict(schedule="manual"), 403)
        self.call("POST", url + "/run", basic, status=403)
        self.call("POST", url + "/run", full, status=409)
        self.call("POST", f"/api/devices/{ids[0]}/install", self.admin,
                  dict(secret=secrets.token_hex(32), roots=[body["source"]], mount="/Volumes/share"))
        self.assertEqual(self.call("POST", url + "/run", full)["push_state"], "requested")
        row = self.call("GET", folders, read)["items"][0]
        self.assertEqual(row["effective_schedule"], "*/15 * * * *")
        self.assertTrue(row["transfer"])
        self.assertNotIn("history", row)
        self.assertNotIn("secret", row)
        self.assertNotIn("/Users/test", self.db.execute("SELECT options FROM jobs").fetchone()[0])
        self.call("DELETE", url, basic, status=403)
        self.call("DELETE", url, full)
        self.call("GET", url + "/status", full, status=404)
        self.call("DELETE", f"/api/access-keys/{kid}", self.admin)
        self.call("GET", "/api/v1/capabilities", full, status=401)

    def test_downloaded_skill(self):
        import io
        import sys
        import zipfile
        self.call("GET", "/api/windows-skill", {}, status=401)
        from contextlib import closing
        with closing(http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)) as client:
            client.request("GET", "/api/windows-skill", headers=self.admin)
            res = client.getresponse()
            self.assertEqual(res.status, 200)
            with zipfile.ZipFile(io.BytesIO(res.read())) as archive:
                paths = ["quantumark-windows/" + name for name in (
                    "SKILL.md", "pair.ps1", "desktop.ps1", "download.ps1", "download.py", "upload.ps1", "upload.py")]
                self.assertEqual(archive.namelist(), paths)
                for path in paths:
                    self.assertEqual(archive.read(path), (BIN.parents[2] / "skills" / path).read_bytes())
        self.call("GET", "/api/agent-skill", {}, status=401)
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        conn.request("GET", "/api/agent-skill", headers=self.admin)
        res = conn.getresponse()
        self.assertEqual(res.status, 200)
        self.assertEqual(res.getheader("Content-Type"), "application/zip")
        with zipfile.ZipFile(io.BytesIO(res.read())) as archive:
            paths = {"quantumark/" + name for name in (
                "SKILL.md", "references/api.md", "scripts/quantumark.py", "agents/openai.yaml")}
            self.assertEqual(set(archive.namelist()), paths)
            for path in paths:
                self.assertEqual(archive.read(path), (BIN.parents[2] / "skills" / path).read_bytes())
            archive.extractall(self.root)
        conn.close()
        _, auth = self.key(run=False)
        config = self.root / "access.json"
        token = auth["Authorization"].split()[1]
        config.write_text(json.dumps(dict(base_url=f"http://127.0.0.1:{self.port}/api/v1", token=token)))
        cmd = [sys.executable, self.root / "quantumark/scripts/quantumark.py", "--config", config]

        def run(args, code=0, body=None):
            result = subprocess.run(cmd + args, capture_output=True, timeout=10, input=body)
            self.assertNotIn(token.encode(), result.stdout + result.stderr)
            self.assertEqual(result.returncode, code, result.stderr)
            if code == 0:
                return json.loads(result.stdout)

        discovery = run([])
        self.assertEqual(discovery["grant"]["mode"], "local")
        self.assertEqual(discovery["spec"]["openapi"], "3.0.3")
        self.assertIn("paths", run(["GET", "/openapi.json"]))
        run(["GET", "//example.com"], 1)
        run(["POST", "/tasks"], 2)
        task = run(["--write", "POST", "/tasks"], body=b'{"name":"test","source":"photos"}')
        self.assertEqual(run(["GET", "/tasks"])["items"][0]["id"], task["id"])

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
