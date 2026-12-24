# AGENTS.md

## 项目概览

一个自托管的备份管理器：网页配置任务，定时把本地目录 / MySQL 转储备份到 115。
Rust 单二进制 + 内嵌单页界面，部署成一个 Docker 容器。

- 任务类型：目录镜像、目录归档（tar+zstd[+age]）、MySQL 备份（mode=dump 连库导出（默认）/ archive 打包数据目录 / mirror 同步数据目录）
- 多设备入站（投递队列）是**独立入口**：从「多设备入站」页创建，存库仍是 `kind='mirror'` +
  `options.inbound`。全局投递目录与默认参数在 `settings.inbound_source`（不建表），
  队列把路径与参数拷进自己的 options，执行期只读任务自身配置。通用镜像表单不提供入站开关
- 目的地：首版只有 CD2（通过它的 gRPC API）
- 存储：SQLite（任务、运行记录、文件索引）+ 一个加密密钥文件
- 灾难恢复：用户在网页上发起，按需读云端目录，把镜像 / 归档 / MySQL 转储恢复到本地；
  可顺带从云端脱敏清单导回目的地与任务配置

## 硬约束（不要违反）

1. **对 115 的读写一律经 CD2 的 gRPC API**（`crate::pb` / `src/cd2`）。
   不要引入 115 的直连通道：p115client、115 网页/开放平台接口、CD2 的 WebDAV、
   `GetDownloadUrlPath` 返回的 115 直链（`get_direct_url` 必须保持 `false`），
   也不要用 CD2 的挂载盘。
2. **程序里不出现 115 的地址、Cookie、令牌**：目的地配置只有"CD2 地址 + CD2 凭据 + 根路径"。
3. **列目录是最贵的操作**：115 侧列目录计入配额，超额返回 `770004`。
   除"索引为空时的一次性认领"外，不要给备份任务新增扫描远端目录的逻辑
   （用户主动发起的灾难恢复会按需读云端目录，属于例外）；
   变化判断以 `files` 表为准。
4. **删除只作用于**索引里记录过、且位于本任务远端目录下的路径。
   源目录为空时不得执行同步删除。
   多设备入站（`MirrorOptions.inbound`）额外两条：只有**已确认**的设备才能凭 `.qm-delete`
   删云端；一台设备的标记只能删**它自己目录下**的路径（跨设备请求必须人工确认）。
5. 令牌/密码：只加密存库（`secret` 列），不进日志、不在接口里回显明文、界面只显示末 4 位。
6. **入站页面的接口不得调用 `Destination` 的任何方法**：队列的真相在 SQLite（三张
   `inbound_*` 表 + `runs.stats`），在 Web 层读云端目录会变成第二个事实来源并吃配额。
7. **入站页面不落库客户端路径**：多根目录的转移脚本（`POST /api/inbound/{id}/plan`）只做
   校验与渲染，源目录来自请求体、只在该请求的内存里。原因：`options` 会被
   `manifest.rs` 原样同步到云端，而客户端的本地路径与服务器无关、存了也保证不了一致。
   同样不要为它预建共享目录——入站队列每轮都会被 `prune_empty_dirs` 清空。

8. **仅在用户明确要求部署时才部署**。日常修改按需在本地构建、测试和验证，不自动更新部署镜像、
   重建或重启运行中的容器，也不自动发布。一次部署请求只适用于当次指定的变更，不延续到后续修改。

## 目录与分层

```text
src/main.rs            入口：配置、日志、存储、调度器、HTTP + 运维子命令 --cd2-check
src/config.rs          QM_* 环境变量（集中读取，别处不要直接读 env）
src/model.rs           任务/目的地/运行记录/限速策略的数据结构
src/secrets.rs         ChaCha20-Poly1305 加解密（密钥 /data/secret.key）
src/store.rs           SQLite：迁移、CRUD、文件索引（files / remote_dirs）、待清理临时文件、归档、恢复记录、会话
src/destination.rs     Destination trait、DestError、路径工具
src/cd2/client.rs      CD2 gRPC 客户端：鉴权、请求闸门、错误分类、流式写入
src/cd2/destination.rs CD2 目的地实现：上传（临时名→校验→改名）、等待完成、读回
src/manifest.rs        云端脱敏配置清单：增量同步、读取、导入（换机迁移时改写任务位置）
src/jobs/mod.rs        运行上下文（日志/统计/取消）、本地扫描、远端目录缓存
src/jobs/mirror.rs     目录镜像
src/jobs/inbound.rs    多设备入站的纯逻辑（候选/预算/游标）+ 多根目录转移脚本的校验与渲染
src/jobs/archive.rs    目录归档
src/jobs/mysql.rs      MySQL 转储
src/jobs/pipeline.rs   子进程流水线（tar/mysqldump → zstd → age，以及恢复用的反向流水线）
src/jobs/restore.rs    灾难恢复：目录镜像 / 归档 / MySQL 转储恢复，回填任务索引
src/jobs/fake.rs       测试用内存目的地（仅 cfg(test)）
src/runner.rs          全局串行的执行器：运行记录、冷却、取消
src/scheduler.rs       cron 调度、错过补跑
src/web/mod.rs          axum 路由、会话鉴权（Cookie + 写操作校验 CSRF 头）、安全响应头
src/web/api.rs          JSON 接口：任务 / 目的地 / 灾难恢复向导
src/web/auth.rs         管理员密码哈希与校验（argon2）
src/web/ui/             内嵌界面（index.html / app.js / style.css）
proto/clouddrive.proto CD2 官方 proto（与 Full-Stack-Media-Library 里的逐字节相同）
scripts/client-push/   客户端推送脚本（Linux/macOS 的 Python、Windows 的 PowerShell，不进镜像）
```

界面是 `src/web/mod.rs` 用 `include_str!` 内嵌的纯静态文件（`src/web/ui/index.html`、
`app.js`、`style.css`）：**没有前端构建步骤**，但改完必须重新 `cargo build` 才会生效。
响应带 CSP（`script-src 'self'`）：界面里不能有内联脚本和 `onclick=` 这类事件属性，JS 一律写在
`app.js`；内联 `style` 属性允许。
`ui/` 下的 `*.bak-*` 是编辑器备份，不是源码，已被 `.gitignore` 忽略，不要改。

## 常用命令

本机 `cargo`、`rustfmt` 都不在 PATH（在 `$HOME/.cargo/bin/`）：先 `export PATH="$HOME/.cargo/bin:$PATH"`，
或者把下面的 `cargo` 换成 `$HOME/.cargo/bin/cargo`。

```bash
cargo build --release --locked
cargo test --locked                 # 单元测试，不联网（83 个）
cargo test --locked mirror          # 只跑镜像相关（按模块路径匹配，正好是 jobs::mirror 的 21 个）
cargo test --locked 删除标记        # 测试名是中文，直接拿名字子串当过滤器
cargo fmt --check                   # 整仓格式检查：目前不通过，见下
rustfmt --edition 2024 src/model.rs  # 只格式化单个文件（加 --check 则只检查）

# 本机直接跑（不要把 QM_DATA_DIR 留在默认的 /data）：
QM_DATA_DIR=./data QM_BIND=127.0.0.1:8790 cargo run

docker compose build && docker compose up -d
docker compose logs -f
# 只读探测 CD2 是否可达、协议是否对得上（不需要令牌）
docker compose exec quantumark /usr/local/bin/quantumark --cd2-check http://192.168.8.114:19798
# 忘记管理员密码时重置（容器内执行）
docker compose exec quantumark /usr/local/bin/quantumark --set-password 新密码
```

格式检查目前**不通过**：存量文件有换行 / `use` 排序差异（纯排版；CI 也不查格式）。
只格式化自己改动的文件，**不要**整体 `cargo fmt` 把无关文件卷进提交。`rustfmt` 碰到
`main.rs` / `mod.rs` 这类声明了子模块的文件会连带处理全部子模块，所以只对叶子文件用。

本机跑着 compose 实例时不要用上面那条 `cargo run`：它占着 8790，并把仓库里的 `./data`
挂成了容器的 `/data`（真实实例的 `secret.key` 和数据库）——端口绑不上，还会和容器
共用同一个数据库（两个调度器）。这种时候用「本机冒烟测试」。

镜像按 `BUILDPLATFORM` 编译、按 `TARGETARCH` 交叉编译，所以交叉构建不需要 QEMU 模拟编译：

```bash
docker buildx build --platform linux/arm64 --output ./out --target binary .   # 只导出二进制
docker buildx build --platform linux/arm64 -t quantumark:arm64 .              # 完整镜像；运行镜像里的 apt 仍需 binfmt
```

## CI 与发版

- CI（`.github/workflows/ci.yml`）：push 到 `main` / PR 只跑 `cargo test --locked`，这是唯一的门禁，
  不查格式、不跑 clippy。推送 `v*` 标签（或手动触发）才做 Release 构建并推多架构镜像
  `ghcr.io/<owner>/quantumark`。
- 镜像标签只有 `latest` 和 `sha-<短提交>`，不发版本号标签；回滚靠 `sha-*`。
- 版本号只记在 `Cargo.toml`（`Cargo.lock` 随构建更新）。发版 = 改版本号、提交
  `chore(release): X.Y.Z`、推 `vX.Y.Z` 标签。compose 里的 `QM_TAG` 只是本地构建镜像的标签，不随版本走。

## 代码约定

- 注释、错误信息、界面文案统一中文；错误用 `Result<T, String>`，面向用户可读。
- 新增配置项：`config.rs` 读取 → `.env.example` → README 环境变量表。
  环境变量只在 `config.rs` 里读（`QM_DATA_DIR` / `QM_BIND` / `QM_ADMIN_PASSWORD` / `QM_LOG`）。
- 子进程工具（`mariadb-dump`/`mariadb`、`zstd`、`age`）由镜像的 runtime 阶段安装
  （见 `Dockerfile`）；新增外部命令要同步装进镜像。
- 容器路径约定：宿主机根只读挂在 `/host`（任务路径从这里选），可写的"收件箱"在
  `/upload`，灾难恢复默认落盘到 `/restore`；状态在 `/data`（SQLite + `secret.key` + 日志）。
  容器根文件系统只读（`read_only: true`）、非 root 运行、丢弃全部 capability：程序要落盘只能写
  这三个挂载点和 `/tmp`（64 MB tmpfs）。需要新的落盘位置就照 `/restore` 的做法加一个具名挂载，
  不要去掉 `read_only`。
- 新的目的地类型：实现 `Destination` trait，在 `runner.rs` 里按 `kind` 构造；
  不要把 CD2 专有的逻辑塞进任务运行器。
- 上传流程不要改成"直接写正式名"：临时名 + 校验 + 改名保证了旧版本在
  新版本校验通过前一直存在，也绕开了 CD2 对同名文件的处理策略。
- 日志里不要出现令牌或密码；任务的凭据只存在 `destinations.secret`（加密）。
- 时间统一用 `chrono::Local`（容器里跟随 `TZ`），数据库里存 unix 秒。

## 运行时要点（改 `cd2/`、`jobs/`、`runner.rs` 前看）

- **所有 CD2 调用都走 `Cd2Client::call()` / `prepare()`**：那里有一道全局 `Gate`，限制同时在途的
  调用数（`policy.rpc_concurrency`）和相邻调用的启动间隔（`policy.rpc_gap_ms`）。绕过它就是绕过限速。
- 任务永远串行：`Runner::start` 只起一个工作协程，备份和灾难恢复共用同一个队列；
  `enqueue` 用 `active` 集合挡住同一任务的重复触发。
- `RunCtx` 是任务里统一的横切入口：日志（同时写 `/data/logs/*.log` 和 stderr）、统计、
  取消检查 `checkpoint()`、连续失败计数 `register_failure()`。
- 错误分类决定控制流：`DestError::RiskControl` 立即中止整轮并写冷却（`policy.cooldown_minutes`，
  期间定时触发跳过、手动触发允许）；其它错误连续失败到 `policy.max_failures` 才中止。
- 上传分两段且成批：`stage_upload` 只把数据写进 `.bmpart`，`commit_uploads` / `commit_batch`
  才等 CD2 传到 115、核对大小、批量改名，一批 `policy.upload_batch` 个。**不要**改回
  「写一个、等一个、再写下一个」，小文件会慢 3 倍以上。
- 批量改名只要有一项失败，RPC 整体报错，但**已处理的项已经生效**：失败后必须回查正式名
  （`cd2/destination.rs` 已经这么做），不能盲目重试。往已存在的正式名上改名会被 115 拒绝，
  而刚上传完的文件要过几秒才出现在 115 的目录列表里，在此之前 CD2 按路径找它会失败：
  所以回退路径里「删旧版本 → 改名」之前先等列表赶上并强制刷新目录（`settle_dirs`），
  否则旧版本删了、新版本还卡在临时名上。明知云端已有同名文件时把 `expect_existing` 置真，
  直接走「先删旧再改名」的常规路径（清单同步就是这么做的）。
- 两个超时互不相干：写流的时限是 `policy.upload_timeout_minutes`（默认 360 分钟）；写完后
  CD2→115 的传输另按「`600s + 批内最大文件大小 / 128KiB/s`，上限 24h」等待，调大前者不会延长后者。
  通道级超时取 `max(上传超时, 180s)`——**新增超过 180s 的控制面调用时要一起抬高这个下限**，
  否则它会被通道超时悄悄压短。
- 不做内容校验，只比大小 + mtime。删除本地前会再 stat 一次（`local_still_matches`），
  因为投递目录里的文件可能在运行途中被客户端换掉。
- `.qm-delete` 删除标记里的路径必须是相对路径且不能越界（`is_safe_rel`）。
- 调度器每 30 秒 tick 一次；对外是标准 5 段 cron（星期 0/7 = 周日），内部换算成 `cron`
  crate 的 Quartz 编号；停机错过的触发按 `policy.misfire_window_s` 补跑一次。
- 更细的数据流说明在 `CLAUDE.md`「运行时数据流」。

## 灾难恢复与配置清单（`jobs/restore.rs`、`manifest.rs`）

- 恢复是「列目录最贵」约束的唯一例外：由用户主动发起，按需现读云端目录；与备份共用串行队列，
  途中命中风控同样写冷却（期间定时备份不会启动）。
- 镜像恢复到某个任务的源目录后，按大小把恢复出来的文件回填该任务的 `files` 索引
  （`backfill_mirror_index`），任务启用后的首跑直接做增量比对；只恢复子目录时不回填。
  行里的 mtime 取落盘后的真实值：云端只记上传时间（秒级），不是文件原本的修改时间。
- 落盘必须是可写目录（界面会建议 `/restore/<任务名>`）。`age` 私钥只在解密期间写进临时文件
  （容器里是 64 MB 的 `/tmp`），离开作用域即删除。
- 云端清单 `<根路径>/quantumark/config/quantumark-manifest.json` **绝不包含**令牌、密码、私钥，只记「是否已存密码」；
  导入的任务一律停用（`enabled = false`），避免本地路径没就绪时定时任务误跑；恢复完成后可由用户显式
  「核对后一键启用」（只启用本次恢复记录实际创建且复核无待确认项的任务，不触发立即运行、遵守冷却）。
- 清单由目的地根路径推导、发现只 `stat` 不列目录：先查新路径，未命中回退旧 `<根路径>/_quantumark/manifest.json`
  （只读，标 legacy）；`RiskControl`/`Permission` 立即上报，`Transient` 重试一次后降级为“未找到 + 原因”。
  `<根路径>/quantumark/`（仅根路径直属首段）是 QuantumArk 保留子树：任务 `remote_dir` 不得落入其内，入站设备名
  不能叫 `quantumark`；镜像 `adopt`/上传/同步删除、镜像恢复扫描、MySQL 转储版本扫描在任务目录覆盖保留路径时跳过
  顶层 `quantumark`；手动浏览可展示并标 reserved。根路径推荐设为备份根（如 `/115open/backup`），清单落地其下。

## 测试与验证

- MySQL 有两条路：`dump`（连库导出，默认）和文件级（archive/mirror）。改任一分支时保持另一条可用。
- 单元测试全部离线，用 `src/jobs/fake.rs` 的内存目的地 `FakeDest` 覆盖任务逻辑：
  首次全传、二次不重传且不读远端、首次认领、改动重传、同步删除、空源目录保护、
  连续失败中止、风控中止、临时文件清理、删除标记与越界路径、灾难恢复、清单导入。
  `fast_policy()` 把所有间隔设为 0，`fake.list_count()` 用来断言有没有读远端。
- gRPC 客户端细节（流式写入、等待 CD2 传到 115、大小校验、读回）只能在实机验证：
  网页「目的地 → 测试连接 / 自检」（自检往 `<根路径>/_selftest` 传一个 64 KiB 随机文件，
  读回比对再删掉）。
- 手动验证远程机器上的服务时，用**该机器自己的地址**（如 `http://192.168.8.114:8790`），
  不要用 `127.0.0.1`。
- 改限速/风控/配额相关逻辑前，先读 README 的「风控与限速（重要）」和「已知限制」；
  改恢复相关行为前读「灾难恢复」；改投递目录 / 删除本地 / 客户端推送脚本前读
  「多设备推送（SMB 中转）」。README 是面向用户的契约，行为和它不一致时要同步改。

## 本机冒烟测试

不需要 CD2，也不要动仓库里的 `./data`：先 `cargo build --release --locked`，再用临时目录起一个实例。

```bash
TMPD=$(mktemp -d)
QM_DATA_DIR="$TMPD" QM_BIND=127.0.0.1:18790 ./target/release/quantumark &    # 初始化设置码打在 stderr
for i in $(seq 50); do curl -s -o /dev/null http://127.0.0.1:18790/health && break; sleep 0.2; done   # 等它就绪
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:18790/health       # 200
curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:18790/api/overview   # 401（未登录）
kill $!; rm -rf "$TMPD"
```

`--cd2-check` 在 CD2 不可达时退出码是 1、只打印 `Error: Transient("tcp connect error")`，
属于预期行为，不是崩溃。

## 修改边界

- `proto/clouddrive.proto` 来自 CD2 官方；升级时整份替换，并用 `--cd2-check` 和自检确认兼容。
- `secrets.rs` 的密文格式（`v1:<nonce>:<ciphertext>`）和 `/data/secret.key` 一旦变更，
  已保存的凭据会解不开；要改就做版本兼容，不要静默换格式。
- 索引表 `files` 的语义是"云端有什么"的唯一事实来源，改结构时要考虑重置后的重新认领成本。
