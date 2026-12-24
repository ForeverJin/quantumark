# 备份管理器

自托管的备份管理器：网页配置任务，定时把本地目录 / MySQL 转储备份到 115。

> **硬约束：所有对 115 的读写都经过 CloudDrive2（CD2）。**
> 程序只认识 CD2 的地址和令牌，调用 CD2 的 gRPC 接口，由 CD2 去访问 115。
> 程序里没有 115 的地址、Cookie 或令牌，也不使用挂载盘、WebDAV 或 115 开放平台接口。
>
> 之所以这么设计：往挂载盘拷贝拿不到"传完了"的信号，也就没法校验、没法在云端轮转旧备份；
> CD2 的接口能拿到上传任务状态和文件大小。

## 功能

- **三类任务**
  - 目录镜像：增量上传，可选"源端删除时云端也删"
  - 目录归档：每次运行打一个 `tar.zst`（可选 `age` 加密），保留最近 N 份
  - MySQL / MariaDB：连库导出（默认，`mariadb-dump`，不锁表），或把 datadir 当文件备份（打包归档 / 按文件镜像）
- **调度**：网页里选"每天 / 每周 / 每月 / 每小时 / 自定义 cron"，时间用时间选择器；支持停机后 24 小时内补跑一次
- **运行记录**：每轮的统计与完整日志，可在网页里看；失败会带上原因
- **上传校验**：只核对大小（不计算 SHA1）；先传临时名、校验通过再改成正式名，旧版本在此之前一直保留
- **风控保护**：全局串行、文件/列目录/删除最小间隔、连续失败次数上限、触发风控后自动冷却
- **灾难恢复**：网页内「灾难恢复」向导 + 云端脱敏配置清单同步（`<根路径>/quantumark/config/quantumark-manifest.json`，不含密码/令牌），本地数据与 `/data` 全部丢失后，在新实例上填 CD2 连接即可一键还原任务配置、目录镜像、归档包与 MySQL 逻辑转储
- **目的地可扩展**：代码里是 `Destination` trait，首版实现 CD2

## 快速开始

前置：一台常开机器（Linux + Docker Compose v2），以及一个**能访问到的 CD2**（同机或同网段都行）。

### 方式一：用现成镜像（推荐）

镜像发布在 GitHub Container Registry，支持 `linux/amd64` / `linux/arm64`，可匿名拉取：

```bash
docker pull ghcr.io/foreverjin/quantumark:latest
```

新建一个部署目录（不需要克隆源码），写入 `docker-compose.yml`：

```yaml
services:
  # 只处理空的、root 所有的挂载根。不会递归修改已有内容。
  init-storage:
    image: busybox:1.37
    user: "0:0"
    network_mode: none
    read_only: true
    cap_drop: [ALL]
    cap_add: [CHOWN]
    security_opt: ["no-new-privileges:true"]
    environment:
      QM_INBOUND_DIR: ${QM_UPLOAD_DIR_MOUNT:-${QM_UPLOAD_DIR:-/upload}}
    volumes:
      - ./data:/data
      - ${QM_UPLOAD_DIR:-./inbox}:${QM_UPLOAD_DIR_MOUNT:-${QM_UPLOAD_DIR:-/upload}}:rw
      - ${QM_RESTORE_DIR:-./restore}:/restore
    command:
      - sh
      - -ec
      - |
        for dir in /data "$$QM_INBOUND_DIR" /restore; do
          if [ "$$(stat -c %u "$$dir")" = 0 ] && entries=$$(ls -A "$$dir") && [ -z "$$entries" ]; then
            chown "${QM_UID:-1000}:${QM_GID:-1000}" "$$dir"
          fi
        done

  quantumark:
    depends_on:
      init-storage:
        condition: service_completed_successfully
    image: ghcr.io/foreverjin/quantumark:latest
    container_name: quantumark
    restart: unless-stopped
    user: "${QM_UID:-1000}:${QM_GID:-1000}"                        # 与 ./data 的属主一致
    environment:
      QM_DATA_DIR: /data
      QM_INBOUND_DIR: ${QM_UPLOAD_DIR_MOUNT:-${QM_UPLOAD_DIR:-/upload}}
      QM_SMB_SHARE: ${QM_SMB_SHARE:-}
      QM_BIND: 0.0.0.0:8790
      QM_ADMIN_PASSWORD: ""                   # 留空则首次启动打印设置码
      QM_LOG: quantumark=info
      TZ: Asia/Shanghai
    volumes:
      - ./data:/data                          # 状态、密钥、日志
      - /:/host:ro                            # 网页里可浏览/备份的宿主机目录
      - ${QM_UPLOAD_DIR:-./inbox}:${QM_UPLOAD_DIR_MOUNT:-${QM_UPLOAD_DIR:-/upload}}:rw
      - ${QM_RESTORE_DIR:-./restore}:/restore:rw
    ports:
      - "8790:8790"
    read_only: true
    tmpfs:
      - /tmp:size=64m,mode=1777
    cap_drop:
      - ALL
    security_opt:
      - no-new-privileges:true
    healthcheck:
      test: ["CMD", "curl", "-fsS", "-o", "/dev/null", "http://127.0.0.1:8790/health"]
      interval: 30s
      timeout: 5s
      retries: 3
      start_period: 10s
```

首次启动时，Compose 默认在部署目录下自动创建 `data`、`inbox` 和 `restore`。多设备备份共用一个 `inbox` 中转目录，无需提前建目录。一次性初始化服务只调整空的、由 root 拥有的挂载根目录属主，不递归修改已有文件。主服务仍以非 root 身份运行。

```bash
docker compose up -d
docker compose logs -f      # 找“初始设置码”
```

打开 `http://<机器 IP>:8790`，然后按下面的「基本使用」配置。

更新到最新镜像：

```bash
docker compose pull
docker compose up -d
```

### 方式二：从源码构建

```bash
cd quantumark
cp .env.example .env     # 按需改：端口、源目录、UID
docker compose up -d --build
docker compose logs -f
```

仓库里的 `docker-compose.yml` 已包含下面的完整配置，`.env` 里的 `QM_*` 会代入 compose 文件。

## compose 部署配置说明

| 配置 | 作用 | 注意 |
| --- | --- | --- |
| `user` | 容器运行用户 | 必须与 `./data` 的属主一致，否则 SQLite 打不开 |
| `./data:/data` | SQLite、加密密钥、运行日志 | 迁移时整个目录一起搬；`secret.key` 丢了凭据要重填 |
| `/:/host:ro` | 只读浏览宿主机目录 | 想缩小范围改成 `/vol1:/host:ro`，容器里就只看得到 `/vol1` |
| `./inbox:/upload:rw` | 可写的“收件箱” | 默认自动检测，部署时将这个专用目录共享给客户端 |
| `./restore:/restore:rw` | 可写的默认恢复目录 | 灾难恢复落盘文件用（保持 `/host:ro` 不变）；也可按任务需要把具体目标目录挂成 `:rw` |
| `ports` | 网页端口 | 默认 `0.0.0.0:8790` 允许局域网访问；只本机访问改 `127.0.0.1:8790:8790` |
| `read_only` + `tmpfs` | 根文件系统只读 | 程序只写 `/data`、`/upload`、`/restore`、`/tmp` |
| `TZ` | 时区 | 影响 cron 触发时间和归档文件名 |
| `cap_drop: ALL` | 去掉 Linux capabilities | 程序不需要任何特权 |

几个易错点：

- 主容器**不以 root 运行**。已有目录请用 `QM_UID`、`QM_GID` 匹配实际属主，并确保 NAS 的 ACL 允许读写和删除。
- 宿主机路径是按**容器内路径**选的：备份 `/vol1/1000/media`，在网页浏览里选 `host → vol1 → 1000 → media`，不要填宿主机的绝对路径。
- 不要把网页端口或 CD2 端口暴露到公网；令牌等同于密码，跨网段请用 VPN。

## 基本使用

### 1. 首次登录

- `QM_ADMIN_PASSWORD` 留空：启动日志会打印一次性的**初始设置码**，打开网页输入它并设置密码。
- 填了 `QM_ADMIN_PASSWORD`：直接用这个密码登录，要求至少 8 位。

设置完成后设置码失效。忘记密码见「重置管理员密码」。

### 2. 添加目的地

「目的地」→ 新增，填：

| 字段 | 示例 | 说明 |
| --- | --- | --- |
| 地址 | `http://192.168.8.114:19798` | CD2 的 gRPC 地址，带 `http://`，默认端口 19798 |
| 根路径 | `/115open` | 115 在 CD2 里的路径；任务的远端目录必须位于它下面 |
| API Token | `...` | 在 CD2 网页创建，权限见「CD2 令牌权限」 |

保存后依次点 **测试连接**、**自检**。自检会上传一个 64 KiB 随机文件、读回比对内容再删掉，用来确认整条上传链路。

不想手动建 Token，也可以填 CD2 的账号密码，点“用账号密码生成最小权限 Token”；账号密码只用于这一次调用，不保存。

### 3. 新建任务

「备份任务」→ 新建，选类型：

| 类型 | 适合 | 远端产物 |
| --- | --- | --- |
| 目录镜像 | 照片、文档等需要“云端和本地一致”的目录 | 与原目录同结构的文件 |
| 目录归档 | 需要留多个历史版本的目录 | 每次一个 `tar.zst[.age]`，保留最近 N 份 |
| MySQL | 数据库备份；再选 mode：`dump` 连库导出（默认，运行中可用）/ `archive` 打包数据目录 / `mirror` 同步数据目录 | 每库一个 `*.sql.zst[.age]`，或数据目录的归档/文件镜像 |

填写要点：

- **源目录**：点「浏览」从 `/host` 里选（只读）。
- **远端目录**：必须在目的地根路径之下，例如 `/115open/backup/media`。
- **调度**：每天 / 每周 / 每月 / 每小时，或自定义 cron（5 段，时区跟随 `TZ`）。
- **排除规则**：镜像任务支持 glob，默认排除常见的临时文件。
- **加密**：归档/导出可选 `age` 公钥加密；私钥只显示一次，容器不保存，丢了无法解密。

### 4. 运行与查看

- **立即运行**：不等调度手动跑一次；运行中可点**停止**。
- **预览**（仅镜像任务）：只计算会新增/修改/删除哪些文件，不上传、不删除。
- **运行记录**：每轮的统计、错误原因和完整日志；失败时先看这里的最后几行。
- 任务全局串行：前一个任务没结束，后一个会排队。

### 5. 维护

```bash
# 更新镜像
docker compose pull && docker compose up -d

# 看日志
docker compose logs -f quantumark
```

- `/data` 也要备份：它记录了“云端文件对应本地哪次修改”，丢了会触发重新认领（多一次列目录配额）。
- 索引异常或想强制重新认领时，在「备份任务」里点该任务的「重置索引」，下次运行会重新读一次远端目录。

## 重置管理员密码

忘记密码时在容器里执行（比 8 位短的密码只适合可信内网）：

```bash
docker compose exec quantumark /usr/local/bin/quantumark --set-password 新密码
```

## CD2 令牌权限

在 CD2 网页创建 API Token，建议把**根目录限制**到 `/115open`（或更窄的备份目录），权限勾选：

| 权限 | 用途 |
| --- | --- |
| 列目录 | 首次认领、大小兜底查询、灾难恢复浏览 |
| 读取（下载） | 自检读回、读取云端清单、灾难恢复下载文件 |
| 建文件夹 | 建备份目录 |
| 建文件 + 写入 | 上传 |
| 改名 | 临时文件转正 |
| 删除 | 同步删除、保留份数轮转、自检清理 |
| 查看传输任务 | 等 CD2 把文件真正传到 115 |

空间信息可选择开启（仪表盘会显示 115 剩余空间）。

嫌麻烦的话，也可以在目的地表单里填 CD2 的**账号密码**，点"用账号密码生成最小权限 Token"：
程序会调用 CD2 的 `CreateToken` 生成令牌，账号密码只用这一次、不保存。

## 任务说明

### 目录镜像

- 以本地索引为准判断增删改，**不重复扫描云端目录**（列目录在 115 侧要计配额）。
- 只有**索引为空**的首次运行会读一次云端备份目录，把大小一致的已有文件认领进来（不校验内容）；之后不再读。
  如果索引丢了，在「备份任务」里点该任务的「重置索引」，下次运行会重新认领。
- **同步删除**默认关闭。开启后只删"索引里记录过、且本次源端不存在"的文件，删除会进 115 回收站。
- **上传后删除本地**（移动式备份）默认关闭。开启后：上传成功的文件会被删掉（或移到本地回收目录），
  本地不留存；本次跳过但索引里已记录的旧文件也会一并清理。和"同步删除"互斥。
  删除本地只以索引记录为准，**不做内容校验**；开启前请确认索引可信。
  删除本地要求源目录是**可写挂载**（Compose 默认将 `./inbox` 挂到 `/upload`），
  只读挂载下删除会失败并在日志里告警，不会假装成功。
- 源目录为空时**不会**执行同步删除（防止挂载失败把云端清空）。
- 客户端可以写 `.qm-delete` 删除标记（JSON 数组，路径相对标记所在目录）。任务会在上传
  之后按标记删除 115 上**索引里记录过、且位于本任务远端目录下**的文件，并清掉索引行；
  标记处理完自动删除。见「多设备推送（SMB 中转）」。
- 多台设备汇总备份（客户端经 SMB 投递到 Armbian，再由一个镜像任务上传）见
  「[多设备推送（SMB 中转）](#多设备推送smb-中转)」。这类任务从「多设备备份」页创建，
  存库仍是目录镜像；在「备份任务」列表里只读，「编辑」会跳回入站页。

### 目录归档

- `tar -cf - -C <上级目录> <目录名> | zstd | [age -r <公钥>]` 流式上传，不落临时文件。
- 打包进程任何一段报错，本次归档会被删除、不记录，避免留下不完整的包。
- 保留份数按同一远端目录下的归档计算。

### MySQL / MariaDB

仪表盘「MySQL 数据库容量」在没有连库导出任务或尚未采集到数据时显示灰色空条，有数据后展示各任务最近一次采集到的源库容量估算（数据和索引大小之和，未压缩）。所有任务的库按容量降序合并为一条分段条，悬停或点按色块查看库名、任务、容量、总占比与采集时间。同一库被多个任务选中时分别计入。采集在导出前通过 information_schema 只查询任务选中的库；超时或无权限时仍继续备份，首页沿用上一次成功的容量数据并标注采集时间。首页数据每 5 秒自动刷新。文件级模式不连接数据库，不参与统计。

新建 MySQL 任务时填写设备名（例如 `fnos`），三种方式默认都按 `<目的地根路径>/backup/<设备名>/mysql/<端口>` 分开存放。根路径以 `/backup` 结尾时不再追加一层。端口默认 3306，文件级备份仅用它标识实例。比如 `/115open/backup/fnos/mysql/3306/wordpress/` 存放 wordpress 库的历次导出。可勾选「自定义远端目录」指定其他位置。已有任务沿用原路径。

三种方式，新建任务时选：

**① 连数据库导出（默认，推荐）**

- 填数据库地址、端口、用户名、密码（密码加密存库，接口不回显），库名留空表示所有非系统库
- 用 `mariadb-dump`（随 mariadb-client 安装，兼容 MySQL 8.x）导出，参数含
  `--single-transaction --quick --routines --triggers --events --hex-blob --no-tablespaces`
- **不锁表、不用停库**；每个库一个文件：`<远端目录>/<库名>/<库名>-<时间>.sql.zst[.age]`
- 账号只要有对应库的读权限即可（`SELECT`，导出存储过程/事件需要相应权限；全库备份用 root）
- 单个库失败不影响其它库；连续失败到阈值整轮停

**② 打包数据目录 / ③ 按文件同步数据目录**

- 备份对象是数据目录文件（`ibdata1`、`*.ibd`、redo/undo、系统库），不连数据库
- 数据目录要在网页里浏览选择（宿主根目录只读挂在 `/host`，datadir 一般是 `/host/var/lib/mysql`）
- **一致性**：数据库运行中拷贝可能不一致。程序会检测 `*.sock`/`*.pid` 并告警，但不会替你停库——
  建议停库或用文件系统快照。一般优先用①
- 默认排除临时文件：`ibtmp1`、`#innodb_temp`、`*.pid`、`*.sock`、`*.err`；redo/binlog 不排除

## 多设备推送（SMB 中转）

多台电脑各自要备份一个目录时，不必给每台建任务：让它们把文件推进 Armbian 的 SMB 共享，
quantumark 用一个镜像任务上传到 115，上传成功后把共享里的文件删掉。共享目录就是投递队列，
服务端只认一个可写的投递目录（下面以 `/upload` 为例；已有部署也可能挂成 `/backuphub`
之类的路径，以 `docker inspect` 里的挂载为准）。

```text
Linux / macOS / Windows ──SMB 推送──> NAS 部署目录下的 inbox
                                             │
                                     镜像任务（源 /upload）
                                             │
                                           115
```

### 部署后共享自动创建的 inbox（一次）

1. 直接运行 `docker compose up -d`。Compose 会在 `docker-compose.yml` 旁自动创建 `inbox`，挂到容器的 `/upload`。再次启动会复用原目录。
2. 在 NAS 的 SMB 设置中共享这个 `inbox`，例如共享名用 `quantumark-inbox`。给客户端写入权限，并确保容器用户可读写和删除客户端创建的文件。不要共享 `data` 或整个部署目录。
3. 所有设备使用同一个共享根。网页生成的脚本投递时会自动创建计划和设备子目录，无需逐个创建或共享。

有现成专用共享时，在首次部署前把以下示例写入 `.env`。`QM_SMB_SHARE` 仅给 Windows 向导预填共享根，不包含队列名、账号或密码。

```ini
QM_UPLOAD_DIR=/srv/smb/quantumark-inbox
QM_SMB_SHARE='\\nas\quantumark-inbox'
```

**旧部署升级**：程序保留已有投递配置和任务路径。如果以前使用仓库 Compose 默认的 `./data/empty-upload`、`./data/restore`，升级前可显式设置 `QM_UPLOAD_DIR=./data/empty-upload`、`QM_UPLOAD_DIR_MOUNT=/upload` 和 `QM_RESTORE_DIR=./data/restore` 继续使用原目录。不会自动搬运积压文件。已设置绝对路径的旧部署继续沿用同路径映射。手动清除的配置不会在重启时自动恢复。

### 网页接入

进入「多设备备份」后，按页面顶部的三个步骤操作。

1. **备份位置**。检查接收存储是否已就绪。未配置 CD2 时，点「配置 CD2 目的地」在当前页填写并保存。核对目的地和云端目录，点「下一步 · 创建计划并添加设备」，默认每小时上传到目的地下的 `backup/<设备名>/`。例如设备 `pc-test` 的 `D:\Photos` 会上传到 `/115open/backup/pc-test/D/Photos`。计划名只用于区分本地投递队列。多个计划共用同一云端目录时，设备名须互不重复。需要调整目录或时间时展开「自定义云端目录或上传时间」。后续电脑直接在已有计划上点「添加设备 · 生成脚本」。只有需要不同的上传时间或目的地时，才在「高级设置 · 多个备份计划」里另建计划。
2. **设备与目录**。核对操作系统，给每台电脑填写唯一设备名。Windows 填写 UNC 共享根，macOS/Linux 先挂载共享并填写实际挂载点。每行填写一个源目录，选择手动执行或定时推送（默认每 30 分钟），点「下一步 · 核对路径」。
3. **下载与执行**。核对路径后将脚本下载到备份目录和共享以外。Windows 双击下载的单个 `.cmd` 文件即可推送一次，窗口会保留结果，按任意键关闭。macOS/Linux 在脚本所在目录执行页面提供的命令。需要定时推送时，单独执行注册命令。点「完成并返回设备列表」，等待定时上传或点击「立即上传本计划」。NAS 扫描到文件后会自动登记设备，列表显示所属计划和最近成功上传时间。

可用「上一步」修改设置，或点「暂存并返回计划」，稍后在同一计划点「继续设置脚本」。每个计划可暂存一份设备草稿，仅保留在当前网页内存中。刷新浏览器、关闭网页或退出登录后草稿会清除，已保存的计划仍在。

下表以计划 1、设备 pc 为例。

| 系统 | 推送一次 | 注册定时 | 取消定时 |
| --- | --- | --- | --- |
| Windows | 双击 `quantumark-1-pc.cmd` | PowerShell 执行 `.\quantumark-1-pc.cmd -Install` | `.\quantumark-1-pc.cmd -Uninstall` |
| macOS / Linux（Python 3） | `python3 quantumark-1-pc.py` | 加 `--install` | 加 `--uninstall` |

定时任务使用当前用户的 Windows 任务计划程序、macOS LaunchAgent 或 Linux systemd 用户定时器。运行时共享必须可访问。安装目录在 Windows 的 `%LOCALAPPDATA%\Quantumark\Quantumark-1-pc` 或其他系统的 `~/.local/share/quantumark/quantumark-1-pc`。可将单独下载的回执配置私密保存为该目录下的 `receipt.json`。取消定时保留脚本和增量清单。修改配置时先取消旧任务，再移走旧安装脚本并重新安装。

### 设备云端容量

仪表盘用一条灰阶容量条展示各设备的占比，暂无占用时显示灰色空条并说明原因。悬停或点按可查看设备名、所属计划、大小和文件数。统计来自本地云端文件索引，按计划和设备名分别计算，只计当前版本，不含待传文件、其他类型的任务和没有设备目录的根文件。不同计划的同名设备分别计入。直接在云盘修改的内容不会自动反映到索引中，重置索引也会清空相应统计。

### 运行与删除

   - **首次推送前**：新计划尚无设备、队列子目录尚未创建且父目录可读时，运行日志提示等待首次推送。已登记设备的队列目录丢失时仍会报错。
   - **设备**：队列子目录下第一层目录名就是设备名。首次出现会自动登记，但要到「多设备备份」
     页点 **允许自动删除云端文件** 之后，这台设备写的删除标记才会被执行（否则一律等人确认）
   - **删除**：客户端的 `.qm-delete` 先落库成账本再执行；只删「索引里有 + 在本任务目录下 +
     本地本轮已不存在」的路径。**一台设备的标记只能删它自己目录下的文件**，跨设备请求需要
     人工确认。「仅确认本次删除」不会授予设备长期删除权限，只有「允许自动删除云端文件」会授权。
     拒绝后，原标记清理前不会重复受理该路径。清理完成后，同一路径可再次提交删除。
     本地又出现同名文件时这次删除会被忽略（可能是重新放回的新版本）
   - **失败隔离**：同一个文件连续失败若干轮后暂停重试（默认 3 轮），内容变化或人工放行后
     恢复；不再出现「一个坏文件每轮重试、永远排不空队列」
   - **积压与受压**：页面显示队列积压、隔离数、待确认删除；投递目录剩余空间低于保留值时
     显示「队列受压」，本轮放宽预算、减小批量，优先排空队列
   - **半成品保护**：`.part`/`.tmp` 永不入队；mtime 不足 120 秒的文件留到下一轮再传
     （Finder 直接粘贴不是原子写）；上传途中源文件被改写则回滚本轮结果、下一轮重试
   - **无版本历史**：云端同一路径只保留最新一份。要历史请另建该设备的目录归档任务

   > 客户端退出码 0 只表示文件已写进共享队列，**不代表已到 115**。以「多设备备份」页队列
   > 清零和运行记录成功为准。

   > 入站队列在「备份任务」列表里是只读的：能看到运行/停止/日志，但「编辑」会跳到
   > 「多设备备份」页，避免从通用镜像表单改出不合法的组合。删掉所有队列之前不能清除投递目录。

### 客户端

仓库里的 `scripts/client-push/` 提供两个脚本：只发送新增/变化的文件，先写 `xxx.part` 再
rename 成正式名，并保留源文件 mtime。**脚本、日志、SMB 凭据都不要放在被备份的目录里**
（会被一起传上 115）。

默认保留源目录名，一台设备一层客户端目录：

```text
--src /data/photos --client laptop  ->  <dest>/laptop/photos/<相对路径>
--flat                              ->  <dest>/laptop/<相对路径>
--subdir 2026/photos                ->  <dest>/laptop/2026/photos/<相对路径>
```

同一客户端可以推多个目录，清单按“布局”（客户端 + 子目录）分别记录；改了 `--src` 的目录名
或 `--subdir` 会被当成新布局，重新全量发送一次。

#### 多个根目录：保留源端的完整层级

一台设备上常有多棵互不相干的目录树，例如 `/user/file1/file2/file3` 和 `/user/code`。默认
布局只取源目录名，它们会挨在同一层（`<设备>/file3`、`<设备>/code`），`/user/file1/file2/`
这段层级就丢了。要用 `--subdir` 显式保留：

```bash
python3 qm_push.py --src /user/file1/file2/file3 --dest /mnt/quantumark-inbox/jin-nas \
  --client armbian --subdir user/file1/file2/file3
python3 qm_push.py --src /user/code --dest /mnt/quantumark-inbox/jin-nas \
  --client armbian --subdir user/code
```

`--subdir` 就是源绝对路径去掉开头 `/`。云端路径随之变成
`<远端目录>/<设备>/user/file1/file2/file3/...` 与 `<远端目录>/<设备>/user/code/...`。

- **一源一 `--subdir`**：同一份清单键（`<共享>::<设备>/<子目录>`）只能对应一个源。两个源
  用同一个 `--subdir`，会互相把对方的文件判成“已删除”，删掉共享副本并写删除标记。
- **两个源不能互为上级/下级**（如 `/user` 与 `/user/code`）：它们会映射到重叠的云端路径。
- `--dest` 必须是 `<共享>/<队列子目录>`，不是共享根，也不是别的队列。
- `--subdir` 不能含 `.` / `..`、空段、反斜杠；Windows 路径用 `qm_push.ps1 -Subdir`。
- 服务端**不会**预建这些目录：入站队列每轮上传成功后都会清空、删掉空目录，客户端脚本每次
  写入前会自己重建。

**旧布局不会自动清理**：改用 `--subdir` 之前推送过的文件在云端是另一条路径
（`<设备>/<目录名>/...`），入站任务不做同步删除，也不会自动认领。确认清理掉旧路径后，
在入站页对这台设备点一次 **重置索引**；否则同 rel、同大小同 mtime 的新文件可能被当成
“已在云端”而跳过上传，本地副本随后被删掉。

网页「添加设备」下载的独立脚本已经包含推送程序，保留完整目录层级（例如 `D:\Photos` 映射为 `D/Photos`）。以下是手动使用原始客户端的可选方式。

Linux / macOS（需要 Python 3，无第三方依赖）。`--dest` 指向**队列自己的子目录**
（默认 `/upload/<队列名>`，`docker inspect` 或入站页能看到确切路径）：

```bash
python3 qm_push.py --src /data/photos --dest /mnt/quantumark-inbox/jin-nas --client laptop-jin
python3 qm_push.py --src /data/photos --dest /mnt/quantumark-inbox/jin-nas --client laptop-jin --dry-run
python3 qm_push.py --src /data/photos --dest /mnt/quantumark-inbox/jin-nas --client laptop-jin --flat
```

已发送清单默认在 `~/.local/state/quantumark-push/<client>.json`，可用 `--state-dir` 改；
`--full` 强制重发当前布局。挂载共享可以用 `mount -t cifs`（Linux）或 Finder / `mount_smbfs`
（macOS），凭据放在系统钥匙串或 credentials 文件里。

Windows：

```powershell
.\qm_push.ps1 -Source D:\photos -Dest \\armbian\quantumark-inbox -Queue jin-nas -Client mypc
.\qm_push.ps1 -Source D:\photos -Dest \\armbian\quantumark-inbox -Queue jin-nas -Client mypc -Subdir 2026\photos
```

清单默认在 `%LOCALAPPDATA%\quantumark-push`；用 SYSTEM 跑计划任务时加
`-StateDir C:\ProgramData\quantumark-push`。用 UNC 路径前先让运行账户能访问共享（`net use`
或凭据管理器）。脚本头部注释里有 `schtasks` 示例。

脚本和双击启动器也放了一份到共享的设备目录（`<dest>/Mac/`、`<dest>/PC/`）。用的时候把
对应文件一起复制到需要备份的根目录：

- **macOS**：复制 `qm_push.py` + `qm_push.command`，双击 `qm_push.command`。首次从共享复制
  过来可能没有执行权限，在终端执行一次 `chmod +x qm_push.command` 即可。默认挂载点不存在时，
  启动器会先在已挂载的 SMB 卷里找 `BackupHub`，找不到就自动打开 `smb://` 连接窗口。
- **Windows**：复制 `qm_push.ps1` + `qm_push.cmd`，双击 `qm_push.cmd`。
- 启动器里已经写好了共享路径和客户端名（`Mac` / `PC`）；换机器或挂载点不同时，改文件开头
  的 `DEST` / `CLIENT`（macOS）或 `QM_DEST` / `QM_CLIENT`（Windows）。`DEST` 要指向
  **队列子目录**（`<共享>/<队列名>`），不是共享根目录——否则文件会落到队列外面，服务端看不到。

也可以继续用命令行（`--src .` 会保留当前目录名）：

```bash
# macOS
cp /Volumes/BackupHub/Mac/qm_push.py /Users/mrqiang/stm32/
cd /Users/mrqiang/stm32
python3 qm_push.py --src . --dest /Volumes/BackupHub/jin-nas --client Mac
```

脚本放在源目录里没关系：客户端会直接跳过 `qm_push.py` / `qm_push.ps1` / `qm_push.command` /
`qm_push.cmd`（以及 `.DS_Store`、`._*`、`*.tmp`/`*.part` 这类文件），不会复制到共享；
服务端的排除规则同样会忽略它们。**不要改脚本名**，或者把新名字同步加进排除规则。

复制性能：默认 **8 个并发**、**不逐文件 fsync**（SMB 上每个 fsync 都是一次同步往返，文件
一多会非常慢）。文件很多时可以试 `--jobs 16`（双击启动器可设 `QM_JOBS=16`，上限 64）；
只有确实需要“写完立刻落盘”时才加 `--fsync`。Finder 直接粘贴看起来快，是因为它不做增量
清单和原子改名，而且每次都得整份重传；脚本首次全量会多出少量元数据开销，之后只发变化的文件。

第一次想省时间，可以先 Finder 把整棵树粘贴到目标目录，再跑一次脚本（或加 `--adopt`）：
脚本会把目标里大小 + mtime（1 秒容差）一致的文件认领进清单，不会重抄一遍；之后正常增量。
认领不做内容校验，同大小且 mtime 也相同的变化识别不了。

清单按“目标共享 + 布局”记录：换挂载点 / 换共享会自动重新全量推一次（服务端按大小 + mtime
去重，不会重复上传）。如果共享里的文件被手工删掉，客户端不会自动发现，用 `--full` 重推
（双击启动器前 `export QM_FULL=1`）。

定时任务示例（客户端先推，服务端任务晚一点跑；两者重叠也不会传半截文件）：

```cron
10 2 * * * /usr/bin/python3 /opt/quantumark/qm_push.py --src /data/photos --dest /mnt/inbox/jin-nas --client laptop-jin
```

#### 可选：队列参数与设备回执

新版客户端支持把「共享根 + 队列子目录」分开传，并可选地查询自己文件的处理结果：

```bash
# --queue 是新写法；旧的 --dest <共享>/<队列> 仍然可用
python3 qm_push.py --src /data/photos --dest /mnt/inbox --queue jin-nas --client laptop-jin

# 带设备回执：先在该设备详情页「启用回执」下载配置文件，再把它传给脚本
python3 qm_push.py --src /data/photos --dest /mnt/inbox --queue jin-nas \
  --client laptop-jin --receipt-config ~/.config/quantumark/laptop-jin.qm-receipt.json

# 常驻：每 300 秒跑一轮（适合前台挂着观察）
python3 qm_push.py --src /data/photos --dest /mnt/inbox --queue jin-nas \
  --client laptop-jin --interval 300
```

Windows 等价写法：`-Queue jin-nas`、`-ReceiptConfig <路径>`、`-IntervalSeconds 300`。

回执配置文件**含明文设备密钥**：放在本机私有目录（`chmod 600`），不要提交 Git、不要放进
被备份的源目录、不要贴到命令行或日志里。撤销回执后旧配置立即失效；撤销「删除信任」是另一
个开关，两者互不影响。

回执只回答"我上一轮推的文件怎么样了"，它**不改变退出码语义**：0 仍只表示本次写入共享成功。
状态含义见「已知限制」一节。

### 注意

- **投递目录是队列，不是存储**：上传成功就会被删，不要手工清理或搬动；客户端源目录才是权威。
- 每个队列只扫自己的子目录（`<投递目录>/<队列名>`），往共享根目录或别的队列子目录里放文件，
  那个队列看不到。
- **删除会同步到云端**：客户端脚本检测到源端删除了“清单里已发送过”的文件时，会在共享里
  写 `.qm-delete` 标记；服务端下一轮删除 115 对应文件并清索引。第一次全量 / `--full`
  不产生删除。Python 和 PowerShell 客户端遇到目录枚举或文件信息读取错误时，会以非零
  退出码停止本轮，不根据不完整的扫描结果删除共享副本或改写删除标记。恢复访问后请重新运行。
- **115 上每个路径只保留最新一份**，不保留历史版本；要历史用目录归档任务。
- 变化判断是大小 + mtime，客户端必须保留 mtime（脚本已经处理）；用别的工具推送时注意。
- 服务端删除本地前会再 stat 一次，任务运行期间客户端换上的新版本会留到下一轮；但同大小、
  同 mtime 的内容替换识别不了（见「已知限制」）。
- 以 `.tmp` / `.part` 结尾的真实文件会被默认排除规则跳过，尽量别用这种名字；macOS 的
  `._*` 元数据文件和 `.DS_Store` 也在默认排除里。
- 客户端脚本 `qm_push.py` / `qm_push.ps1` 在默认排除里：放在源目录不会上传、也不会被删；
  改了脚本名就要同步把新名字加进排除规则。
- 客户端子目录在上传清空后会被清理掉（空目录不保留），脚本每次写入前都会重建，属正常现象。
- 投递目录要留够磁盘：每轮任务之间新增的数据都先落在 Armbian 上。

## 灾难恢复

本地机器或磁盘全部损坏（含 QuantumArk 自己的 `/data`）后，在新机器上拉起一个全新容器，只需要填写必要的连接配置即可从云盘快速恢复：

### 方式一：网页「灾难恢复」向导（推荐）

1. **云端配置清单（平时自动维护）**：
   - 备份任务成功后，程序会自动把脱敏后的目的地、任务与策略清单增量同步到 `<根路径>/quantumark/config/quantumark-manifest.json`（也可在「目的地」页点 **同步清单** 立即上传）。
   - 清单**绝不包含**任何 CD2 令牌、CD2 密码、MySQL 密码或 `age` 私钥。
   - **存放约定**：清单由目的地根路径推导，推荐的根路径是**备份根目录**（如 `/115open/backup`），此时清单位于 `/115open/backup/quantumark/config/quantumark-manifest.json`，与所有备份同处一处。`<根路径>/quantumark/` 是 QuantumArk 保留目录（`config/` 放配置，未来其它 QuantumArk 数据也可放其下），请不要把用户备份放进去，也不要手工改名或删除其中的内容。清单被误删后点一次「同步清单」或下次同步会自动重建。
   - **旧位置兼容与迁移**：旧版本写在 `<根路径>/_quantumark/manifest.json` 的清单仍会被读取（界面标注“旧位置，下次同步后迁移”），但不会自动向上级目录探测。从旧版本升级、或把目的地根路径从 `/115open` 改为 `/115open/backup` 时，建议顺序：先在原根路径点一次「同步清单」→ 在目的地编辑页改根路径为 `/115open/backup`（保存时会校验该目的地所有任务的远端目录都在新根路径之下）→ 再点一次「同步清单」→ 确认新文件存在 → 手工删除旧的 `/115open/_quantumark/`（或空目录由手动同步清理，界面会给出完整路径提示）。
2. **新实例一键恢复**：
   - 打开网页（空实例仪表盘直接有「从云盘灾难恢复」入口，或点侧栏「灾难恢复」）。
   - **连接云盘**：填写 `CD2 地址`、`根路径`（建议填备份根目录，如 `/115open/backup`，清单与所有备份都在这里）和 `API Token`（需含「列目录」与「读取」权限），点 **连接并扫描云端备份**。若没找到清单，界面会列出已检查的候选路径与原因，并提示可把根路径改成备份根目录；「手动浏览云端目录」始终可用。
   - 扫描遇到风控/限流会立即停止剩余任务并提示（不会继续放大请求）；清单损坏时应可用手动浏览继续恢复。
   - **凭据须另行保管**：云端清单不含 CD2 Token、MySQL 密码和 `age` 私钥。灾前请把管理员密码（或 `QM_ADMIN_PASSWORD` / 获取设置码的方法）、CD2 Token、MySQL 密码、`age` 私钥单独妥善保存；`age` 私钥丢失则加密归档/转储无法解密。
   - **选择恢复内容**：
     - 检测到云端清单后，自动列出所有可恢复的任务以及归档 / MySQL 各库的历史版本（默认选中最新）；可勾选「同时还原 QuantumArk 目的地与任务配置」（还原后的任务**默认停用定时调度**，防止空目录误运行）。
     - 若是旧备份尚无清单，可直接点「手动浏览云端目录」逐层选择目录镜像、`.tar.zst[.age]` 归档或按 MySQL 多库扫描目录。
   - **填写按需凭据与落盘路径**：
     - 选中了 MySQL 逻辑转储时填目标数据库地址、账号和密码（支持先点「测试 MySQL 连接」，也支持改名导入到测试库），导入前会自动建库（`utf8mb4`）。
     - 选中了 `.age` 加密备份时粘贴 `age` 私钥（仅在解密期间写入 `/tmp` 的 `0600` 临时文件，结束后立即覆写清零删除）。
     - 文件/归档恢复时，若原路径当前只读（例如 `/host:ro`），界面会自动标出并建议可写目录（如 `/restore/<任务名>`），你也可以按任务需要修改为任意已挂载的可写目录。
   - **换机器 / 改路径时让还原后的任务直接可用**（勾选了「同时还原任务配置」后出现「换机迁移」设置）：
     - 文件类任务（目录镜像、目录归档、MySQL 文件级方式）的源目录默认跟随对应恢复项的目标目录，可手动改；归档包解压后带原目录名，所以归档任务默认指向「解压目录/原目录名」。
     - 「连库导出」任务改为连接下方填写的数据库（地址 / 端口 / 用户名），并可把这次填写的数据库密码加密保存到任务里，启用备份时不用再填。
     - 只改本次新导入的任务，本地已有的同名任务保持不动；新机器上 CD2 的根路径与清单不同（如 `/115open` → `/115`）时，任务的远端目录会自动换到新根路径下。
   - 点 **开始灾难恢复**，实时查看进度与日志；镜像恢复默认跳过本地已存在且大小一致的文件，中断后可从断点续跑。备份与恢复全局串行互斥，同样受风控冷却保护。
   - **目录镜像恢复完会回填任务索引**：恢复到某个镜像任务的新源目录后，恢复出来的文件会直接写进该任务的文件索引（按大小认领，与首次认领一样不校验内容）。启用备份后第一次运行直接做增量比对，不再读一遍云端目录；只恢复了子目录时不回填，留给首次运行整体认领。

### 方式二：手动命令行恢复（脱离程序的兜底）

归档/转储都是标准格式，即便不运行 QuantumArk，用对应命令行工具也可直接还原：

```bash
# 连库导出的转储
age -d -i key.txt inventory_db-20261125-030000.sql.zst.age | zstd -d | mariadb -h 192.168.8.139 -u admin -p inventory_db
# 未加密时
zstd -d inventory_db-20261125-030000.sql.zst | mariadb -h 192.168.8.139 -u admin -p inventory_db

# MySQL 数据目录（务必先停库，还原到一个空目录）
age -d -i key.txt mysql-data-20261125-030000.tar.zst.age | zstd -d | tar -xf - -C /var/lib/mysql
# 未加密时
zstd -d mysql-data-20261125-030000.tar.zst | tar -xf - -C /var/lib/mysql

# 普通目录归档
age -d -i key.txt media-20261125-030000.tar.zst.age | zstd -d | tar -xf - -C /path/to/restore
```

镜像任务的文件在 115 上就是普通文件，也可以直接在 115 网页里下载。

`age` 密钥对在"设置 → 任务表单 → 生成密钥对"里生成，**私钥只显示一次**，容器不保存；
丢了私钥就无法解密对应归档。

## 风控与限速（重要）

115 对列目录/上传有访问配额，超额会返回 `770004`（文档里记录过多次触发，恢复时间从几分钟到次日不等）。
默认策略是按现有项目经验定的，都在「设置」页可调：

| 项 | 默认 | 说明 |
| --- | --- | --- |
| 任意 CD2 调用间隔 | 50 ms | 相邻两次调用的**启动**间隔（不再串行等待） |
| 同时在途的 CD2 调用数 | 4 | 并发上限；调到 1 退回完全串行 |
| 每批同时上传的文件数 | 128 | 一批写进临时名后一起等 CD2 传到 115，先传完的先改名 |
| 文件之间间隔 | 300 ms | **批次之间**的最小间隔（原来是每个文件之间） |
| 列目录间隔 | 1000 ms | 仅首次认领时用 |
| 删除间隔 | 1000 ms | 同步删除与轮转 |
| 上传状态轮询 | 10 s | 轮询的上限间隔；刚建任务时从 300 ms 起步快速收敛 |
| 单个文件上传超时 | 360 分钟 | 一个文件写进 CD2 的时限；大文件按 115 上行速度可能要几小时 |
| 连续失败中止 | 3 次 | 避免循环重试放大拦截 |
| 风控冷却 | 60 分钟 | 命中风控后定时任务暂停，可手动触发 |

**小文件为什么以前很慢**：115 侧每个文件有固定的建文件/传输/改名开销，
早先的实现是「写一个 → 等它传到 115 → 改名 → 写下一个」，所以耗时只与
**文件数**成正比、与字节数无关（实测 306 字节的文件也要 2 秒）。现在同一批
文件会一起进入 CD2 的上传队列并行传输，先传完的先改名腾位。实测 900 个
小文件从约 2.3 秒/个降到约 0.7 秒/个，CD2 自己的上传节奏成为瓶颈。

命中 `770004` 时把「同时在途的 CD2 调用数」调回 1、把「每批同时上传的文件数」
调小（例如 8），就能退回原来更保守的节奏。

**不要把网页或 CD2 的端口暴露到公网。** 令牌等同于密码，请放在可信内网，跨网段用 VPN。

## 环境变量

程序会读取的环境变量（`TZ` 由 chrono 使用）：

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `QM_DATA_DIR` | `/data` | 数据目录（SQLite、密钥、运行日志） |
| `QM_INBOUND_DIR` | `/upload` | 初次启动时检测的容器内投递目录，Compose 按实际挂载点传入 |
| `QM_SMB_SHARE` | 空 | Windows 设备向导的 UNC 共享根提示，禁止包含凭据 |
| `QM_BIND` | `0.0.0.0:8790` | 网页监听地址 |
| `QM_ADMIN_PASSWORD` | 空 | 首次启动的管理员密码；留空则打印一次性设置码 |
| `QM_LOG` | `quantumark=info` | 日志级别（`RUST_LOG` 风格） |
| `TZ` | 系统时区 | 定时任务与文件名使用这个时区 |

`docker-compose.yml` / `.env` 里还会用到这些（由 compose 代入，程序本身不读）：

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `QM_HOST_ROOT` | `/` | 宿主机上挂到 `/host`（只读）的路径，决定网页里能选到哪些目录 |
| `QM_UPLOAD_DIR` | `./inbox` | Compose 自动创建的宿主机投递目录，默认挂到容器的 `/upload` |
| `QM_UPLOAD_DIR_MOUNT` | 未指定宿主目录时为 `/upload`，否则同 `QM_UPLOAD_DIR` | 容器内挂载点；默认跟随宿主机路径，想沿用旧的 `/upload` 就设成 `/upload` |
| `QM_RESTORE_DIR` | `./restore` | 宿主机上挂到 `/restore`（可写）的路径，灾难恢复的默认落盘目录 |
| `QM_UID` / `QM_GID` | `1000` | 容器用户；`./data` 必须归它所有 |
| `QM_PORT` / `QM_PUBLISH` | `8790` / `0.0.0.0` | 网页端口与绑定地址 |
| `QM_IMAGE` | `ghcr.io/foreverjin/quantumark:latest` | 使用的镜像；本地构建时设为 `quantumark:local` |
| `BUILDER_BASE` / `RUNTIME_BASE` | `rust:1-bookworm` / `debian:bookworm-slim` | 构建用的基础镜像（被墙时可换镜像站） |
| `CARGO_BUILD_JOBS` | `4` | 构建并行度 |
| `CARGO_REGISTRY_MIRROR` | 空 | crates.io 镜像，例如 `sparse+https://rsproxy.cn/index/` |

## 数据与状态

- `/data/quantumark.db`：任务、目的地、运行记录、文件索引（SQLite，WAL）
- `/data/secret.key`：敏感字段加密密钥（0600）。**这个文件丢了，已保存的令牌/密码就解不开，需要重新填**
- `/data/logs/`：每轮运行的日志，保留 30 天

备份管理器自己的 `/data` 也值得备份——它记录了"云端哪个文件对应本地哪次修改"。
你可以再建一个目录归档任务把 `/data` 打进去（注意其中含加密密钥）。

## 镜像与构建

### 现成镜像

- 地址：`ghcr.io/foreverjin/quantumark`
- 架构：`linux/amd64`、`linux/arm64`（多架构 manifest，`docker pull` 会自动选择）
- 标签：

| 标签 | 来源 |
| --- | --- |
| `latest` | 最近一次构建（标签或手动触发） |
| `sha-<短提交>` | 对应提交，便于回滚（不发布版本号标签） |

回滚时把 compose 里的镜像固定到某个提交，再重新拉起：

```yaml
image: ghcr.io/foreverjin/quantumark:sha-abc1234
```

```bash
docker compose pull && docker compose up -d
```

### 本地构建

```bash
# 当前架构（镜像名要与 QM_IMAGE 一致，否则 compose 仍会去拉 GHCR）
QM_IMAGE=quantumark:local docker compose build
QM_IMAGE=quantumark:local docker compose up -d

# 交叉编译 arm64
docker buildx build --platform linux/arm64 -t quantumark:local-arm64 --load .
```

arm64 的编译阶段在构建机上交叉完成，但 runtime 阶段安装 `mariadb-client` / `zstd` / `age` 需要能执行 arm64 二进制。
构建机没注册 binfmt 时会报 `exec format error`：在目标机器上原生 `docker compose build`，
或执行 `docker run --privileged --rm tonistiigi/binfmt --install arm64` 注册一次。

### CI

`.github/workflows/ci.yml`：

- push 到 `main` / PR：只跑 `cargo test --locked`，不构建 Release、不推镜像。
- 推送 `v*` 标签：测试通过后构建 Release 二进制，并推送 amd64 + arm64 镜像（`sha-*` / `latest`）。
- 手动触发：走标签的构建流程，镜像打 `sha-*` / `latest`。

## 已知限制

- 单实例部署，任务全局串行（这是刻意的：115 的配额不适合并发）
- **不做内容校验**：上传后只核对大小，不计算 SHA1；首次认领也按大小认领，同名同大小但内容不同的文件不会被发现
- **上传后删除本地**（SMB 中转）只能按大小/mtime 判断，删除前会复核一次；客户端必须保留 mtime
- SMB 中转时目标目录会被清空，普通 rsync 增量不适用，客户端需自备“已发送清单”（见「多设备推送」）
- 删除同步依赖客户端清单：清单丢失或 `--full` 时发现不了源端删除，需要在 115 手动删
- 镜像任务在 115 上每个路径只保留最新版本；需要历史版本用目录归档任务
- 单个大文件上传/下载失败后按文件重传（镜像恢复支持跳过本地已存在同大小文件实现文件级断点续跑）
- MySQL 数据目录只做文件级拷贝，不保证运行中拷贝的一致性（见上文）
- 灾难恢复需要 CD2 令牌具备「读取」与「列目录」权限，且恢复本地文件要求目标挂载点可写（如 `/restore:rw`）
- 灾后回填的镜像索引按大小认领、不校验内容：恢复目标目录里原本就有、且和云端同大小的文件会被当作已备份
- 开启「上传后删除本地」的镜像任务在回填索引后，启用运行会按该设置清掉本地已确认在云端的文件（数据仍在云端）
- **目录镜像恢复出来的文件，修改时间是该版本上传到云端的时间，不是原文件的修改时间**：CD2 的上传接口不传源文件时间，115 上只记了上传时间（归档包解压出来的文件不受影响，tar 里带着原时间）。恢复到客户端后，按大小 + mtime 判断变化的推送脚本（`qm_push`）会把这些文件当成有变化而重传一遍
- 目录归档需要在本机临时读一遍源目录，源目录很大时耗时较长
- 首次认领最多读 5000 个远端目录，超过就停止认领（其余按需要上传处理）
- **SMB 写入没有设备级隔离**：设备身份就是队列子目录下的第一层目录名，能写共享的人也能冒充
  别人。可选的回执密钥只限制「查询自己文件的状态」，不限制写入。真正的隔离要在共享层按设备
  划分账号与 ACL；防线仍是「设备确认」与「标记只能删自己目录下的文件」
- 改队列的**名称或子目录**等于换了一个投递目录：本轮的续传游标与失败隔离记录会清空（设备确认保留）
- 客户端**默认看不到上传结果**：退出码 0 只代表写进了共享队列。配置回执后可以按上轮清单查询
  每个文件的状态（`confirmed` / `pending` / `retrying` / `quarantined`），查询只读 SQLite，
  不列云端目录
- 回执按「相对路径 + 大小 + mtime」匹配，区分不了同大小同时间的内容替换；外部手工修改云端
  内容不会反映到索引里
- 多设备备份的任务不做首次认领：队列里的文件是瞬态副本，按大小认领可能把旧版本当成本轮结果

## 开发

```bash
$HOME/.cargo/bin/cargo test --locked      # 单元测试，不联网
$HOME/.cargo/bin/cargo build --release --locked
rustfmt --edition 2024 --check src/*.rs src/**/*.rs
```

代码约定和"不要违反的约束"见 [AGENTS.md](AGENTS.md)。

### 本地前端热更新

在本机启动 QuantumArk（端口 8790），使用 Node.js 22 或更高版本，在项目根目录运行：

```bash
node scripts/dev-ui.mjs
```

打开 http://localhost:5173/ ，按 Ctrl+C 停止开发服务。无需安装 npm 依赖。

- 保存 `src/web/ui/style.css` 会直接替换样式，页面和输入内容保持不变。
- 保存 `src/web/ui/app.js` 或 `index.html` 会刷新当前页面。刷新前请先保存编辑内容，密码等临时输入不会保留。
- 仅监听本机回环地址。接口转发到本机 8790，使用真实数据。请勿向外网开放开发端口。
- 8790 仍提供编译时内嵌的页面。正式发布前需要重新构建，修改 Rust 代码也需要重新编译。
