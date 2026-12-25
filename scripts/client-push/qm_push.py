#!/usr/bin/env python3
"""把本机目录增量推送到 quantumark 的 SMB 投递目录（Linux / macOS）。

背景：
  服务端会把投递目录里上传成功的文件删掉，所以目标目录不能当作“远端状态”来
  做 rsync 增量。这个脚本在本机保存一份“已发送清单”（路径 → 大小 + mtime），
  每次只发送新增/变化的文件，并保证写入是原子的：
      先写 <文件名>.part -> rename 成正式名
  `.part` 会被服务端的默认排除规则跳过。

目录结构（默认保留源目录名）：
  --src /data/photos --client laptop  ->  <dest>/laptop/photos/<相对路径>
  --flat                              ->  <dest>/laptop/<相对路径>
  --subdir 2026/photos                ->  <dest>/laptop/2026/photos/<相对路径>

用法：
  python3 qm_push.py --src /data/photos --dest /mnt/quantumark-inbox --client laptop-jin
  python3 qm_push.py --src ~/Documents --dest /Volumes/inbox --client macbook --dry-run
  python3 qm_push.py --src /data/photos --dest /mnt/inbox --client nas --full
  python3 qm_push.py --src /data/photos --dest /mnt/inbox --client nas --flat
  python3 qm_push.py --src /data/photos --dest /mnt/inbox --client nas --adopt

新写法（共享根与队列分开，可选设备回执与常驻）：
  python3 qm_push.py --src /data/photos --dest /mnt/inbox --queue jin-nas --client nas
  python3 qm_push.py --src /data/photos --dest /mnt/inbox --queue jin-nas --client nas \
      --receipt-config ~/.config/quantumark/nas.qm-receipt.json
  python3 qm_push.py --src /data/photos --dest /mnt/inbox --queue jin-nas --client nas --interval 300

  --receipt-config 指向网页「启用回执」时下载的配置文件，里面是明文设备密钥：
  放在本机私有目录（chmod 600），不要提交 Git、不要放进被备份的源目录。
  回执只查询自己文件的状态（confirmed / pending / retrying / quarantined），
  不改变退出码语义：0 仍只表示本次写进共享成功。

第一次想用 Finder 粘贴省时间：先把整棵树粘到 <dest>/<client>/<目录名>/，再跑
一次脚本（首次运行会自动认领，也可以显式加 --adopt）。大小 + mtime（1 秒容差）
一致的文件直接记入清单，不会重抄；之后正常增量。

注意：
  - 默认 8 个并发复制文件（`--jobs` 可调，上限 64），且不逐文件 fsync；SMB 上大量
    小文件时串行 + fsync 会非常慢，确实需要严格落盘时再加 `--fsync`。
  - 脚本自身、`.DS_Store`、`._*`、`*.tmp/*.part` 等默认直接跳过，不占 SMB 往返；
    服务端本来也会排除这些。
  - 目标目录是队列，不是存储：服务端上传成功后会删掉文件，不要手工清理/搬动。
  - 源端删除的文件会写进共享里的 `.qm-delete` 标记（路径列表）；服务端下一轮会删掉
    115 上对应的文件并清索引。只对“清单里记过、已经发送过”的文件生效；第一次全量
    或 --full 不会产生删除。
  - 只按大小 + mtime 判断变化，必须保留源文件的 mtime（本脚本会保留）。
  - 改了 --dest / --src / --client / --subdir 都会被当成新目标，重新全量发送一次
    （服务端会按大小+mtime 去重，不会重复上传）；同一客户端可以推多个目录，
    清单按“目标共享 + 布局”分别记录。共享里的文件被手工删掉时，用 --full 重推。

退出码：0 全部成功；1 有文件失败；2 参数/挂载等致命错误。
"""

from __future__ import annotations

import argparse
import errno
import http.client
from urllib.parse import urlsplit
import json
import os
from pathlib import Path
import re
import stat
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from typing import Iterator, NoReturn

MANIFEST_VERSION = 2
DEFAULT_JOBS = 8
COPY_BUFSIZE = 4 * 1024 * 1024
SAVE_EVERY = 20
# 认领粘贴过来的文件时，允许 mtime 有 1 秒误差（SMB/文件系统时间精度）
ADOPT_MTIME_TOLERANCE_NS = 1_000_000_000
CLIENT_RE = re.compile(r"^[A-Za-z0-9._-]+$")

# 这些文件不用推：服务端本来也会排除，客户端直接跳过可以省掉 SMB 往返
TOOL_FILES = {"qm_push.py", "qm_push.ps1", "qm_push.command", "qm_push.cmd"}
SKIP_FILES = {".DS_Store", "Thumbs.db"}
SKIP_DIRS = {"@eaDir", "#recycle", ".stfolder"}
# 删除标记：客户端写给服务端的“这些文件已从源端删除”，服务端处理完会删掉它
TOMBSTONE = ".qm-delete"


def is_ignored(name: str) -> bool:
    if ".qm-managed" in name.lower():
        return True
    if ".qm-receipt" in name.lower() or (name.startswith("quantumark-") and ".qm-access" in name and name.endswith(".json")) or name in TOOL_FILES or name in SKIP_FILES or name == TOMBSTONE:
        return True
    if name.startswith("._") or name.startswith(".Trash"):
        return True
    return name.endswith((".tmp", ".part", ".bmpart"))


def log(msg: str) -> None:
    print(f"{time.strftime('%Y-%m-%d %H:%M:%S')} {msg}", flush=True)


def fail(msg: str, code: int = 2) -> NoReturn:
    print(f"{time.strftime('%Y-%m-%d %H:%M:%S')} 错误: {msg}", file=sys.stderr, flush=True)
    raise SystemExit(code)


def default_state_dir() -> str:
    base = os.environ.get("XDG_STATE_HOME") or os.path.join(
        os.path.expanduser("~"), ".local", "state"
    )
    return os.path.join(base, "quantumark-push")


def normalize_subdir(value: str) -> str:
    """校验并规范化共享里的目标子目录（相对 <dest>/<client>）。"""
    text = value.strip().replace("\\", "/").strip("/")
    if not text:
        return ""
    parts = text.split("/")
    for part in parts:
        if part in ("", ".", ".."):
            fail(f"--subdir 不合法（不能有 / 开头、空段或 ..）: {value}")
        if any(ord(ch) < 0x20 for ch in part):
            fail(f"--subdir 含有控制字符: {value}")
    return "/".join(parts)


def load_manifest(path: str) -> dict:
    """返回 {"<client>/<subdir>": {rel: {size, mtime_ns}}}；坏文件按首次运行处理。"""
    try:
        with open(path, "r", encoding="utf-8") as f:
            data = json.load(f)
        if not isinstance(data, dict) or data.get("version") != MANIFEST_VERSION:
            return {}
        layouts = data.get("layouts")
        return layouts if isinstance(layouts, dict) else {}
    except FileNotFoundError:
        return {}
    except (OSError, ValueError) as exc:
        log(f"警告: 读取清单失败，按首次运行全量处理（{exc}）")
        return {}


def save_manifest(path: str, layouts: dict) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = f"{path}.tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump({"version": MANIFEST_VERSION, "layouts": layouts}, f, ensure_ascii=False)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


def load_pending(base: str) -> set[str]:
    """读取共享里的删除标记（还可能包含上一轮没被服务端处理掉的路径）。"""
    path = os.path.join(base, TOMBSTONE)
    try:
        with open(path, "r", encoding="utf-8") as f:
            data = json.load(f)
    except FileNotFoundError:
        return set()
    except (OSError, ValueError) as exc:
        log(f"警告: 读取删除标记失败，按空处理: {exc}")
        return set()
    if isinstance(data, str):
        data = [data]
    if not isinstance(data, list):
        return set()
    return {x for x in data if isinstance(x, str) and x}


def save_pending(base: str, pending: set[str]) -> None:
    path = os.path.join(base, TOMBSTONE)
    if not pending:
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        return
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8", opener=no_links) as f:
        json.dump(sorted(pending), f, ensure_ascii=False)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


def walk_files(root: str, exclude=()) -> Iterator[tuple[str, str]]:
    """产出 (绝对路径, 相对路径)；不跟随符号链接，跳过目录链接。"""
    stack = [root]
    while stack:
        current = stack.pop()
        try:
            with os.scandir(current) as entries:
                for entry in entries:
                    if entry.name in exclude or entry.is_symlink():
                        continue
                    if entry.is_dir(follow_symlinks=False):
                        if entry.name not in SKIP_DIRS:
                            stack.append(entry.path)
                    elif entry.is_file(follow_symlinks=False):
                        if is_ignored(entry.name):
                            continue
                        rel = os.path.relpath(entry.path, root).replace(os.sep, "/")
                        yield entry.path, rel
        except OSError as exc:
            # 不完整的 seen 会把未读到的文件误判为删除。
            fail(f"扫描 {current} 失败，本轮停止，不同步删除: {exc}", 1)


def mkdirs(path: str) -> None:
    """服务端清空本地时会删掉空目录，所以每次写之前都重建一次。"""
    for attempt in range(2):
        try:
            os.makedirs(path, exist_ok=True)
            return
        except OSError:
            if attempt == 1:
                raise


# 同一目录里有很多文件时，只 mkdir/stat 一次，省掉每个文件的 SMB 往返
_dir_cache: set[str] = set()
_dir_lock = threading.Lock()


def ensure_dir(path: str, force: bool = False) -> None:
    if not force:
        with _dir_lock:
            if path in _dir_cache:
                return
    mkdirs(path)
    with _dir_lock:
        _dir_cache.add(path)


def try_adopt(target: str, st: os.stat_result) -> str | None:
    """目标里已有同名文件时，判断能不能直接认领。

    返回 "exact"（大小 + mtime 一致）、"size"（大小一致但 mtime 不同，通常是
    Finder 粘贴把 mtime 改成了复制时间）或 None。

    用于“第一次直接 Finder 粘贴到共享，再用脚本做增量”：不再把整棵树重抄一遍。
    "size" 认领后会把目标文件的 mtime 校正回源文件，避免服务端每次都当新文件。
    """
    try:
        dst = os.stat(target)
    except OSError:
        return None
    if not stat.S_ISREG(dst.st_mode) or dst.st_size != st.st_size:
        return None
    if abs(dst.st_mtime_ns - st.st_mtime_ns) <= ADOPT_MTIME_TOLERANCE_NS:
        return "exact"
    return "size"


def no_links(path, flags):
    return os.open(path, flags | getattr(os, "O_NOFOLLOW", 0))


def managed_open(path, flags):
    # Darwin O_NOFOLLOW_ANY rejects symlinks in intermediate components too.
    return os.open(path, flags | 0x20000000)


def _copy_data(src: str, part: str, do_fsync: bool) -> None:
    opener = managed_open if sys.platform == "darwin" and not os.path.isabs(part) else no_links
    with open(src, "rb", opener=opener) as fin, open(part, "wb", opener=opener) as fout:
        while True:
            chunk = fin.read(COPY_BUFSIZE)
            if not chunk:
                break
            fout.write(chunk)
        fout.flush()
        if do_fsync:
            os.fsync(fout.fileno())


def copy_atomic(src: str, dst: str, st: os.stat_result, do_fsync: bool, receipt=False) -> int:
    """写入 dst.part，设置 mtime，再 rename 成 dst。

    默认不逐文件 fsync：SMB 上每个 fsync 都是一次同步往返，文件一多会非常慢。
    4 MiB 一块，减少写入次数；并发由调用方控制。
    """
    part = f"{dst}.part"
    parent = os.path.dirname(dst) or "."
    ensure_dir(parent)
    try:
        try:
            _copy_data(src, part, do_fsync)
        except FileNotFoundError:
            # 目标目录可能刚好被服务端清掉了；源文件还在就重建一次再试
            if not os.path.exists(src):
                raise
            ensure_dir(parent, force=True)
            _copy_data(src, part, do_fsync)
        os.utime(part, ns=(st.st_atime_ns, st.st_mtime_ns))

        # rename 前再确认源文件没在被写；否则这一份可能是半新旧混合。
        now = os.stat(src)
        if now.st_size != st.st_size or now.st_mtime_ns != st.st_mtime_ns:
            try:
                os.unlink(part)
            except OSError:
                pass
            raise ChangedDuringCopy()

        queue_ns = os.stat(part).st_mtime_ns if receipt else st.st_mtime_ns
        os.replace(part, dst)
        return queue_ns
    except BaseException:
        try:
            if os.path.exists(part):
                os.unlink(part)
        except OSError:
            pass
        raise


class ChangedDuringCopy(Exception):
    pass


def check_receipts(config_path, client, subdir, files, src, dest, share):
    """只向配置指定的服务发送设备内的相对路径和版本，不跟随重定向。"""
    path = os.path.realpath(os.path.expanduser(config_path))
    for root in (src, share):
        if os.path.normcase(path).startswith(os.path.normcase(os.path.realpath(root).rstrip(os.sep) + os.sep)):
            fail("回执配置必须放在源目录和共享目录之外")
    try:
        with open(path, encoding="utf-8-sig") as f:
            config = json.load(f)
        url = urlsplit(config["url"])
        token = config["token"]
        if not dest.replace(os.sep, "/").endswith("/" + config["queue"]):
            fail("回执配置与投递队列不一致")
        secure = url.scheme == "https"
        if not (secure or (url.scheme == "http" and
                (url.hostname in ("localhost", "127.0.0.1", "::1") or config.get("allow_http") is True))):
            fail("回执配置需要 HTTPS 或明确允许的内网 HTTP")
        if (not url.hostname or url.username or url.query or url.fragment
                or config["device"] != client or not re.fullmatch("[0-9a-f]{64}", token)
                or not re.fullmatch("/api/inbound/[0-9]+/receipts", url.path)):
            fail("回执配置无效或设备名不一致")
        connection = http.client.HTTPSConnection if secure else http.client.HTTPConnection
        conn = connection(url.hostname, url.port, timeout=15)
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        fail("无法读取回执配置，请重新下载")
    keys = list(files)
    try:
        for offset in range(0, len(keys), 256):
            batch = keys[offset:offset + 256]
            rows = [{"rel": (subdir + "/" if subdir else "") + rel,
                     "size": files[rel]["size"],
                     "mtime_ns": files[rel].get("queue_ns", files[rel]["mtime_ns"])}
                    for rel in batch]
            body = json.dumps({"device": client, "files": rows}, ensure_ascii=False).encode()
            conn.request("POST", url.path, body, {"Content-Type": "application/json",
                                                  "Authorization": "Bearer " + token})
            response = conn.getresponse()
            if response.status != 200:
                raise ValueError()
            states = json.loads(response.read(32768))["states"]
            if not isinstance(states, list) or len(states) != len(batch) or any(
                    x not in ("confirmed", "pending", "retrying", "quarantined") for x in states):
                raise ValueError()
            for rel, state in zip(batch, states):
                files[rel]["receipt"] = state
    except (OSError, http.client.HTTPException, ValueError, KeyError, TypeError):
        log("回执查询失败，请检查网络和设备授权。本轮继续投递新文件，不据此补发")
        return False
    finally:
        conn.close()
    return True


def report_capacity(args, device, size, count):
    """多根目录逐个运行，只有全部成功才发布一次设备快照。"""
    if args.capacity_batch:
        with args.capacity_batch.open("a+", encoding="ascii") as batch:
            batch.write(f"{size} {count}\n")
            batch.seek(0)
            rows = [tuple(map(int, line.split())) for line in batch]
        if len(rows) != args.capacity_count:
            return
        size, count = map(sum, zip(*rows))
    # 空文件名携带总量，创建即完整；旧服务会忽略 .tmp。
    device.mkdir(parents=True, exist_ok=True)
    marker = device / f".qm-capacity-v1-{time.time_ns()}-{size}-{count}.tmp"
    marker.touch(exist_ok=False)
    log(f"已上报本地容量：{count} 个文件，{size} 字节")


def main() -> int:
    ap = argparse.ArgumentParser(
        description="把目录增量推送到 quantumark 的 SMB 投递目录"
    )
    ap.add_argument("--exclude-name", action="append", default=[], help="排除指定文件名或目录名")
    ap.add_argument("--src", required=True, help="要备份的本地目录")
    ap.add_argument("--dest", required=True, help="SMB 投递目录的挂载点（本机路径）")
    ap.add_argument("--client", required=True, help="客户端名，会作为投递目录下的第一层子目录")
    ap.add_argument(
        "--subdir",
        default=None,
        help="共享里的目标子目录（默认用源目录名；支持 a/b 这样的多级）",
    )
    ap.add_argument(
        "--flat",
        action="store_true",
        help="不保留源目录名，内容直接放在 <dest>/<client>/ 下",
    )
    ap.add_argument("--state-dir", default=default_state_dir(), help="已发送清单的存放目录")
    ap.add_argument("--queue", help="以 --dest 为共享根，自动建立指定队列子目录")
    ap.add_argument("--capacity-batch", type=Path, help=argparse.SUPPRESS)
    ap.add_argument("--managed-stats", type=Path, help=argparse.SUPPRESS)
    ap.add_argument("--smb-device", type=int, help=argparse.SUPPRESS)
    ap.add_argument("--smb-identity", help=argparse.SUPPRESS)
    ap.add_argument("--capacity-count", type=int, default=1, help=argparse.SUPPRESS)
    ap.add_argument("--interval", type=int, default=0, help="每轮结束后等待的秒数，0 只执行一次")
    ap.add_argument("--receipt-config", help="设备专用回执配置文件，放在源目录和共享目录之外")
    ap.add_argument("--full", action="store_true", help="忽略清单，全部重发")
    ap.add_argument(
        "--adopt",
        action="store_true",
        help="先检查目标里已有的文件（例如 Finder 粘贴的），大小和 mtime 一致就认领，不重复复制",
    )
    ap.add_argument("--dry-run", action="store_true", help="只列出要发送的文件，不写入")
    ap.add_argument(
        "--jobs",
        type=int,
        default=DEFAULT_JOBS,
        help=f"并发复制文件数（默认 {DEFAULT_JOBS}，上限 64；小文件多时调大）",
    )
    ap.add_argument(
        "--fsync",
        action="store_true",
        help="每写完一个文件强制落盘（更稳妥，但在 SMB 上会慢很多）",
    )
    args = ap.parse_args()
    if args.interval < 0 or (args.interval and (args.full or args.adopt or args.dry_run)):
        fail("常驻模式需正数间隔，不能与全量、认领或预览同时使用")
    while True:
        _dir_cache.clear()
        try:
            result = push_once(args)
        except SystemExit as exc:
            if not args.interval or exc.code != 1:
                raise
            result = 1
        if not args.interval:
            return result
        log(f"本轮退出码 {result}，{args.interval} 秒后再次推送")
        time.sleep(args.interval)


def push_once(args) -> int:

    if args.jobs < 1 or args.jobs > 64:
        fail("--jobs 需要在 1..64 之间")
    if args.full and args.adopt:
        fail("--full 和 --adopt 不能同时使用")

    src = os.path.abspath(os.path.expanduser(args.src))
    dest = os.path.abspath(os.path.expanduser(args.dest))
    client = args.client.strip()

    if args.smb_identity and os.path.realpath(src) != src:
        fail("源目录包含符号链接")
    if not os.path.isdir(src):
        fail(f"源目录不存在或不是目录: {src}")
    if not os.path.isdir(dest):
        fail(f"投递目录不存在（SMB 没挂上？）: {dest}")
    if args.queue is not None:
        queue = normalize_subdir(args.queue)
        if not queue or os.path.isabs(args.queue) or ":" in queue:
            fail("--queue 必须是共享内的相对路径")
        dest = os.path.join(dest, *queue.split("/"))
    if not CLIENT_RE.match(client) or client in (".", ".."):
        fail("--client 只能包含字母、数字、点、下划线、短横线，且不能是 . 或 ..")
    if args.subdir is not None and args.flat:
        fail("--subdir 和 --flat 不能同时使用")

    if args.flat:
        subdir = ""
    elif args.subdir is not None:
        subdir = normalize_subdir(args.subdir)
        if not subdir:
            fail("--subdir 不能为空（想放到 <client>/ 下就直接用 --flat）")
    else:
        subdir = normalize_subdir(os.path.basename(src))
        if not subdir:
            fail("源目录是根目录，请用 --subdir 指定共享里的目录名")

    # 防止把投递目录自己卷进源目录，越传越多
    try:
        if os.path.commonpath([src, dest]) == src:
            fail("投递目录不能位于源目录里面")
    except ValueError:
        pass  # Windows 不同盘符

    if args.smb_identity:
        # Keep all writes relative to a live SMB cwd, even after a forced unmount.
        if not args.queue or sys.platform != "darwin":
            fail("需要 macOS SMB 共享和队列")
        os.chdir(args.dest)
        if os.stat(".").st_dev != args.smb_device or args.smb_device == os.stat("/Volumes").st_dev:
            fail("共享已断开")
        dest = queue
    base = os.path.join(dest, client, *subdir.split("/")) if subdir else os.path.join(dest, client)
    if args.smb_identity and Path(base).resolve() != Path.cwd() / base:
        fail("中转目录包含符号链接")
    try:
        mkdirs(base)
    except OSError as exc:
        fail(f"投递目录不可写（检查 SMB 挂载和属主）: {base}: {exc}")

    state_abs = os.path.abspath(os.path.expanduser(args.state_dir))
    if state_abs == src:
        fail("--state-dir 不能就是源目录本身")
    # 清单目录在源目录内部时，跳过它，避免把清单自己也推上去
    skip_prefix = state_abs + os.sep if (state_abs + os.sep).startswith(src + os.sep) else None

    # 清单按「目标共享 + 布局」分开存：换挂载点/换共享会被当成新目标重新全量推一次，
    # 不会出现“清单说已发送、但新的目标目录里其实没有文件”的情况。
    identity = os.path.join(args.smb_identity, queue) if args.smb_identity else dest
    layout = f"{identity}::{client}/{subdir}" if subdir else f"{identity}::{client}"
    log(f"目标目录：{base}（并发 {args.jobs}）")

    manifest_path = os.path.join(state_abs, f"{client}.json")
    layouts = load_manifest(manifest_path)
    first_for_layout = layout not in layouts
    # 首次推送（清单里还没有这个目标）：先看目标里是不是已经有人粘贴好了；
    # --adopt 可以随时强制做一次对账。
    adopt_mode = args.adopt or (first_for_layout and not args.full)
    if adopt_mode:
        log("先检查目标里已有的文件（大小 + mtime 一致就认领，不重复复制）")

    old = {} if args.full else layouts.get(layout)
    if not isinstance(old, dict):
        old = {}
    files = dict(old)
    layouts[layout] = files
    seen = set()
    pending = load_pending(base)

    total = sent = skipped = adopted = adopted_fixed = failed = 0
    source_bytes = sent_bytes = 0
    receipts_ok = False
    if args.receipt_config:
        receipts_ok = check_receipts(args.receipt_config, client, subdir, files, src, dest,
                                      os.path.expanduser(args.dest))
        if not receipts_ok:
            failed += 1
    tasks: list[tuple[str, str, os.stat_result, str]] = []

    excluded = set(args.exclude_name)
    for abs_path, rel in walk_files(src, excluded):
        if skip_prefix and abs_path.startswith(skip_prefix):
            continue
        total += 1
        seen.add(rel)
        pending.discard(rel)  # 文件又回来了：取消之前的删除
        try:
            st = os.stat(abs_path)
        except OSError as exc:
            fail(f"读取 {rel} 失败，本轮停止，不同步删除: {exc}", 1)

        source_bytes += st.st_size
        target = os.path.join(base, *rel.split("/"))

        adopt = try_adopt(target, st) if adopt_mode else None
        if adopt:
            if adopt == "size":
                if args.dry_run:
                    log(f"[dry-run] 认领 {rel}（按大小，mtime 会校正）")
                else:
                    try:
                        os.utime(target, ns=(st.st_atime_ns, st.st_mtime_ns))
                    except OSError as exc:
                        log(f"警告: {rel} 认领后校正 mtime 失败: {exc}")
                    else:
                        adopted_fixed += 1
            elif args.dry_run:
                log(f"[dry-run] 认领 {rel}（目标已有）")
            files[rel] = {"size": st.st_size, "mtime_ns": st.st_mtime_ns, "receipt": "pending"}
            if args.receipt_config and not args.dry_run:
                try:
                    files[rel]["queue_ns"] = os.stat(target).st_mtime_ns
                except OSError:
                    pass
            adopted += 1
            continue

        if not adopt_mode:
            prev = files.get(rel)
            unchanged = (
                not args.full
                and isinstance(prev, dict)
                and prev.get("size") == st.st_size
                and prev.get("mtime_ns") == st.st_mtime_ns
            )
            if unchanged:
                if (not receipts_ok or prev.get("receipt") in ("confirmed", "quarantined")
                        or os.path.lexists(target)):
                    skipped += 1
                    continue
                log(f"回执未确认且中转副本缺失，补发 {rel}")

        if args.dry_run:
            log(f"[dry-run] 发送 {rel}（{st.st_size} 字节）")
            sent += 1
            sent_bytes += st.st_size
            continue
        tasks.append((abs_path, rel, st, target))

    # 并发复制：SMB 上大量小文件时，串行 + 每文件 fsync 会慢得离谱
    if tasks:
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            futures = {}
            for abs_path, rel, st, target in tasks:
                fut = pool.submit(copy_atomic, abs_path, target, st, args.fsync, bool(args.receipt_config))
                futures[fut] = (rel, st)

            for fut in as_completed(futures):
                rel, st = futures[fut]
                try:
                    queue_ns = fut.result()
                except ChangedDuringCopy:
                    failed += 1
                    log(f"跳过 {rel}: 复制过程中文件又变了，留到下一轮")
                    continue
                except OSError as exc:
                    failed += 1
                    if exc.errno in (errno.EIO, errno.ENOSPC, errno.ENOTCONN):
                        log(f"错误: 写入 {rel} 失败，可能 SMB 断开或磁盘满: {exc}")
                        for fut in futures:
                            fut.cancel()
                        break
                    log(f"错误: 写入 {rel} 失败: {exc}")
                    continue

                files[rel] = {"size": st.st_size, "mtime_ns": st.st_mtime_ns,
                              "queue_ns": queue_ns, "receipt": "pending"}
                sent += 1
                sent_bytes += st.st_size
                log(f"已发送 {rel}（{st.st_size} 字节）")
                if sent % SAVE_EVERY == 0:
                    save_manifest(manifest_path, layouts)

    # 删除：清单里记过、本次源端没看到的文件 → 写删除标记，服务端下一轮删云端
    deleted = [rel for rel in files if rel not in seen and not excluded.intersection(rel.split("/"))]
    if deleted:
        for rel in deleted:
            pending.add(rel)
            if args.dry_run:
                log(f"[dry-run] 将删除云端 {rel}")
                continue
            # 顺手删掉共享里还没上传的副本，免得服务端先传再删
            target = os.path.join(base, *rel.split("/"))
            try:
                os.unlink(target)
            except FileNotFoundError:
                pass
            except OSError as exc:
                log(f"警告: 删除共享副本 {rel} 失败: {exc}")
        if args.dry_run:
            log(f"检测到 {len(deleted)} 个文件已删除（dry-run，不写标记）")
        else:
            log(f"检测到 {len(deleted)} 个文件已删除，写入删除标记")

    marker_ok = True
    if not args.dry_run:
        try:
            save_pending(base, pending)
        except OSError as exc:
            marker_ok = False
            failed += 1
            log(f"错误: 写删除标记失败（{base}）: {exc}")

    if marker_ok:
        # 删除请求已经落到共享里，清单可以安全地删掉这些条目
        for rel in deleted:
            files.pop(rel, None)

    if not args.dry_run:
        try:
            save_manifest(manifest_path, layouts)
        except OSError as exc:
            failed += 1
            log(f"错误: 保存清单失败（{manifest_path}）: {exc}")

    if not failed and not args.dry_run:
        try:
            if args.managed_stats:
                args.managed_stats.write_text(json.dumps(dict(sent=sent, sent_bytes=sent_bytes)))
            report_capacity(args, Path(dest) / client, source_bytes, total)
        except OSError as exc:
            log(f"警告：容量上报失败，已发送的文件不受影响：{exc}")

    if receipts_ok:
        states = [f.get("receipt", "pending") for f in files.values()]
        log(f"回执：已确认 {states.count('confirmed')}，待确认 {states.count('pending')}，"
            f"重试中 {states.count('retrying')}，已隔离 {states.count('quarantined')}")
    log(
        f"完成：扫描 {total}，发送 {sent}（{sent_bytes} 字节），"
        f"认领 {adopted}（校正 mtime {adopted_fixed}），未变化 {skipped}，失败 {failed}"
    )
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except KeyboardInterrupt:
        print("已中断", file=sys.stderr)
        raise SystemExit(130)
