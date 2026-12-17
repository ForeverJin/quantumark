# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

自托管的备份管理器：网页配置任务，定时把本地目录 / MySQL 转储备份到 115。Rust 单二进制 +
`include_str!` 内嵌单页界面，部署为一个 Docker 容器。

**所有对 115 的读写都经过 CloudDrive2（CD2）的 gRPC 接口**（`src/cd2`、`build.rs` 生成的
`crate::pb`）。程序里不存在 115 的地址、Cookie、令牌，也不使用挂载盘 / WebDAV / 115 直链
（`get_direct_url` 必须保持 `false`）。这条约束决定了下面几乎所有设计。

完整约束、风控背景和面向用户的行为契约见 [AGENTS.md](AGENTS.md) 和
[README.md](README.md)（README 是用户契约，改动行为时要同步更新）。

## 常用命令

本机 `cargo` 不在 PATH，用 `$HOME/.cargo/bin/cargo`（或先 `export PATH="$HOME/.cargo/bin:$PATH"`）。

```bash
cargo build --release --locked
cargo test --locked                                   # 单元测试，不联网（当前 111 个）
cargo test --locked mirror                            # 按名字过滤，只跑镜像相关
cargo test --locked 删除标记                           # 测试名是中文，直接按子串过滤
cargo fmt --check                                     # 格式检查（见下方说明）

# 本机直跑：不要把 QM_DATA_DIR 留在默认的 /data
QM_DATA_DIR=./data QM_BIND=127.0.0.1:8790 cargo run

docker compose build && docker compose up -d && docker compose logs -f
docker compose exec quantumark /usr/local/bin/quantumark --cd2-check http://192.168.8.114:19798
docker compose exec quantumark /usr/local/bin/quantumark --cd2-rm http://192.168.8.114:19798 /115open/_test
docker compose exec quantumark /usr/local/bin/quantumark --set-password 新密码
```

交叉编译不需要 QEMU 模拟编译（Dockerfile 在 `BUILDPLATFORM` 上按 `TARGETARCH` 交叉编译）：

```bash
docker buildx build --platform linux/arm64 --output ./out --target binary .   # 只导出二进制
docker buildx build --platform linux/arm64 -t quantumark:arm64 .              # 完整镜像（runtime 的 apt 仍需 binfmt）
```

CI（`.github/workflows/ci.yml`）：push 到 `main` / PR 只跑 `cargo test --locked`；推送 `v*`
标签才构建 Release 二进制并推 `ghcr.io/<owner>/quantumark`（`latest` + `sha-<commit>`）。

**格式检查目前是失败的**：仓库没有 `rustfmt.toml`，`cargo fmt --check` 在 16 个文件上有差异
（全是换行与 `use` 排序，无语义变化），CI 也不检查格式。改某个文件时顺手 `cargo fmt` 那个文件
即可，**不要**整体跑 `cargo fmt` 把无关文件卷进提交。注意 `rustfmt` 也不在 PATH，要用
`$HOME/.cargo/bin/cargo fmt`；AGENTS.md 里那条 `rustfmt --edition 2024 ...` 直接跑会 127。

## 运行时数据流

```
web (axum)  ──enqueue──>  Runner（单工作协程，全局串行）
                             │  运行记录 / 日志文件 / 取消标志 / 风控冷却
                             ├─> jobs::mirror | archive | mysql
                             │        └─ 本地扫描 → 与 files 索引比对 → 决定增删改
                             ├─> jobs::pipeline（tar · mariadb-dump │ zstd │ age，流式，不落盘）
                             └─> dyn Destination（trait）
                                    └─ Cd2Destination ─> Cd2Client ─> CD2 gRPC ─> 115
```

- `Runner::start` 起一个循环消费 `mpsc`，所以**任务永远串行**（115 配额不适合并发）；
  同一任务不会并发跑，`enqueue` 用 `active` 集合挡重入。
- `RunCtx` 是任务里唯一的横切入口：日志（同时写 `/data/logs/*.log` 和 stderr）、统计、
  取消检查（`checkpoint()`）、失败计数。
- `DestError` 的分类决定控制流：`RiskControl` 立即中止整轮并由 `runner.rs` 写冷却
  （`settings.cooldown_until`，期间定时触发跳过、手动触发允许）；其它错误按连续失败计数
  （`policy.max_failures`）决定是否中止。
- `Cd2Client` 里有一道全局 `Gate`：限制同时在途的调用数（`policy.rpc_concurrency`）
  和相邻调用的**启动**间隔（`policy.rpc_gap_ms`）。新增任何 CD2 调用都要走
  `call()` / `prepare()`，否则会绕过限速。
- 上传分两段：`stage_upload` 只把数据写进 `.bmpart`，`commit_uploads` 才等 CD2
  传到 115、核对大小、批量改名。镜像任务按 `policy.upload_batch` 一批批走，
  先传完的先发布。**不要**改回「一个写完等完再写下一个」——小文件会慢 3 倍以上。
- 两个互不相干的超时别混：写流（`write_to_file_stream`）的 deadline 是
  `Policy::upload_timeout_minutes`（默认 360 分钟）；写完之后的 CD2→115 传输由
  `commit_batch` 另按 `600s + 大小/128KiB/s`（上限 24h）等待。调大前者不会延长后者。
  通道级超时取 `max(上传超时, 180s)`——**新增超过 180s 的控制面调用时要把这个下限一起抬**，
  否则它会被通道超时悄悄压短（旧版本 120s 就这样压掉过列目录的 180s）。
- `scheduler.rs` 每 30 秒 tick 一次：对外收标准 5 段 cron（星期 0/7=周日），内部换算成
  `cron` crate 的 Quartz 编号并补秒位；启动/改表达式时按 `misfire_window_s` 补跑一次。

## 不能破坏的不变量

1. **`files` 表是「云端有什么」的唯一事实来源**。除「索引为空时的一次性认领」
   （`mirror::adopt`，按大小认领、最多列 5000 个远端目录）外不要新增读远端目录的逻辑——
   115 侧列目录计配额，超额返回 `770004`。已知目录用 `remote_dirs` 表持久化缓存。
   备份任务之外唯一读远端目录的地方是用户主动发起的灾难恢复（`jobs/restore.rs`）：它按需
   现读云端目录，目录镜像恢复到某个任务的源目录后会按大小回填该任务的 `files` 索引
   （行里的 mtime 取落盘后的真实值：云端只记上传时间且是秒级，不是本地文件原来的修改时间）。
2. **删除只作用于索引里记录过、且位于本任务远端目录下的路径**；源目录为空时不得执行同步
   删除；`.qm-delete` 标记里的路径必须是相对路径且不能越界（`is_safe_rel`）。
3. **上传是「临时名 `.bmpart` → 等 CD2 传到 115 → 核对大小 → 改名」**，不要改成直接写正式
   名：旧版本在新版本校验通过前必须一直存在。上传失败要清理临时文件（风控命中时除外），
   中断残留记在 `pending_uploads`，下轮开跑前清掉。批量改名有个坑：一批里只要有一项失败，
   RPC 整体报错，但**已处理的项已经生效**——失败后必须回查正式名，不能盲目重试。
   还有一个坑（实机踩过）：往已存在的正式名上改名会被 115 拒绝，而刚上传完的文件要过几秒
   才出现在 115 的目录列表里，在此之前 CD2 按路径找它会失败。所以回退路径里「删旧版本 →
   改名」之前必须先等列表赶上并强制刷新目录（`settle_dirs`），否则旧版本删了、新版本还卡在
   临时名上。明知云端已有同名文件时把 `expect_existing` 置真，直接走「先删旧再改名」的常规路径。
4. **不做内容校验**：只比大小 + mtime。删本地前会再 stat 一次（`local_still_matches`），
   因为投递目录（SMB 中转）里客户端可能在运行途中换上新版本。
5. 令牌/密码只加密存库（`destinations.secret` / `jobs.secret`），不进日志、不在接口回显，
   界面只显示末 4 位。`secrets.rs` 的 `v1:<nonce>:<ciphertext>` 格式和 `/data/secret.key`
   一旦变更，已存凭据就解不开——要改就做版本兼容。

## 代码结构

| 位置 | 职责 |
| --- | --- |
| `src/main.rs` | 入口、运维子命令（`--cd2-check` / `--cd2-rm` / `--set-password`）、管理员初始化、日志清理 |
| `src/config.rs` | **唯一**读取环境变量的地方（`QM_*`）；新增配置项要同步 `.env.example` 和 README |
| `src/model.rs` | 任务/目的地/运行记录/`Policy` 数据结构；`*_row` 带密文，对外结构不带 |
| `src/store.rs` | SQLite（WAL，单连接 + `Mutex`）：建表即迁移，CRUD，索引、待清理临时文件、归档、会话 |
| `src/destination.rs` | `Destination` trait、`DestError` 分类、路径工具；新目的地实现这个 trait 并在 `runner.rs` 按 `kind` 构造 |
| `src/cd2/client.rs` | 鉴权（Token 直用 / 账号密码换 JWT 并自动重取）、`Gate` 限速、错误分类、流式写入 |
| `src/cd2/destination.rs` | 上传流程编排、等待 CD2 传完（读 CD2 本地任务列表，不走 115）、`probe` / 自检读回 |
| `src/manifest.rs` | 云端脱敏配置清单（`<root>/quantumark/config/quantumark-manifest.json`）增量同步、读取与安全导入（新任务默认停用；换机迁移时可改写新导入任务的源目录 / 数据库地址） |
| `src/jobs/` | `mod.rs` 公共设施（扫描、`RunCtx`、目录缓存、保留份数）+ 各任务与灾难恢复引擎（`restore.rs`、`SinkPipeline`）+ 入站纯逻辑与多根目录脚本渲染（`inbound.rs`）+ `fake.rs` |
| `src/web/` | axum 路由、Cookie 会话 + CSRF 头校验、JSON 接口、内嵌界面（`ui/`） |
| `proto/clouddrive.proto` | CD2 官方 proto，升级时整份替换并用 `--cd2-check` + 自检确认兼容 |

界面是 `src/web/mod.rs` 里 `include_str!` 内嵌的静态文件（`index.html` / `app.js` /
`style.css`）：**没有前端构建步骤，但改完必须重新 `cargo build` 才生效**。`ui/*.bak-*` 是
编辑器备份，已被 `.gitignore` 忽略，不是源码。

## 测试与验证

- 单元测试全部离线，用 `src/jobs/fake.rs` 的内存 `FakeDest` 覆盖任务逻辑：首次全传、二次不
  重传且不读远端（`list_count`）、首次认领、改动重传、同步删除、空源目录保护、连续失败中止、
  风控中止、临时文件清理、删除标记与越界路径。`fast_policy()` 把所有间隔设为 0。
- 多设备入站（`MirrorOptions.inbound`，默认关闭）另有独立规则：设备名取 `rel` 首段、
  只有确认过的设备才能凭 `.qm-delete` 删云端、一台设备的标记只能删它自己目录下的路径、
  失败按 `(job_id, rel)` 跨轮隔离、单轮预算用 `settings.inbound_cursor_<job_id>` 续取。
  新语义**只挂在 inbound 分支**：普通镜像任务仍走 `process_tombstones`，存量 SMB 用户零变化。
  新增任何入站行为时，先确认 `inbound.is_none()` 的路径没有被波及。
  「生成转移脚本」（`POST /api/inbound/{id}/plan`）只是同一条入站规则的另一入口：纯函数校验
  + 渲染 sh，源目录来自请求体、不落库（`options` 会被 manifest 同步到云端），也不预建任何
  共享目录（每轮 `prune_empty_dirs` 会清空）。
  入站任务只能从「多设备入站」页创建/编辑（`POST/PUT /api/inbound`）：全局投递目录与默认参数
  存 `settings.inbound_source`，`build_inbound_options` 把 `delete_local=true`、`sync_delete=false`、
  `local_trash=None` 写死并拼出队列自己的子目录（`<投递目录>/<队列名或 subdir>`）。
  **全局源只是新建默认值**，执行期只读任务自身的 options；所以 `normalize_options` 里的入站分支
  降级成了兜底校验。改队列名或子目录会清游标与失败隔离（设备确认保留）。
- gRPC 细节（流式写入、等待 CD2 传到 115、大小校验、读回）无法单测，只能在实机验证：
  网页「目的地 → 测试连接 / 自检」（自检上传 64 KiB 随机文件、读回比对再删）。
- 手动验证远程机器上的服务要用**该机器自己的地址**（如 `http://192.168.8.114:8790`），
  不要用 `127.0.0.1`。
- MySQL 有两条分支：`mode=dump`（连库导出，默认）和文件级（`archive` / `mirror`），改任一
  分支时保持另一条可用。
- 容器路径约定：宿主机根只读挂在 `/host`，可写的投递目录在 `/upload`，状态在 `/data`。
  新增外部命令（`tar` / `zstd` / `age` / `mariadb-*` 之外）要同步装进 Dockerfile 的 runtime 阶段。
- 时间统一用 `chrono::Local`（容器里跟随 `TZ`），数据库里存 unix 秒。

## 本机冒烟测试

不需要 CD2、不动仓库里的 `./data` 就能验证服务起得来（初始化设置码会打到 stderr，
可用它走完网页的首次设置；不要把它写进任何文件）：

```bash
TMPD=$(mktemp -d)
QM_DATA_DIR="$TMPD" QM_BIND=127.0.0.1:18790 ./target/release/quantumark &
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:18790/health   # 200
curl -s -X POST http://127.0.0.1:18790/api/overview                     # 401（未登录）
```

`--cd2-check` 在 CD2 不可达时退出码是 1、只打印 `Error: Transient("tcp connect error")`，
属于预期行为，不是崩溃。
