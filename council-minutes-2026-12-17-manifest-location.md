# Council minutes — 云端配置清单（manifest）存放位置（最终：`/115open/backup/quantumark/config/quantumark-manifest.json`）

日期：2026-12-17 · 成员：存储与兼容性工程师 · 恢复与风控工程师 · 产品/文档与迁移工程师 · 主席：main

> 议题：QuantumArk 的云端配置清单（manifest）放在哪里。演进：起初清单固定放在 `<目的地根路径>/_quantumark/manifest.json`（用户嫌根目录太乱）→ 用户明确最终目的“坏盘/换系统/换机后部署 docker，直接凭 115 就能恢复配置”→ 用户否决隐藏文件 → 用户指定备份根 `/115open/backup` → 用户最终指定：**清单存到 `/115open/backup/quantumark/config/quantumark-manifest.json`；以后 quantumark docker 的相关配置都放 `config` 里，其他东西也可以放 `quantumark` 里**。
> 范围外：只形成方案，不改代码；不涉及清单内容格式变更、凭据存储重做、任务引擎改动、加密方案重做。

## Decision（三方一致，APPROVE，草案 v5）

1. **路径与保留目录**：清单固定在 `<root>/quantumark/config/quantumark-manifest.json`（`<root>` 为目的地根路径 / 恢复时填的根路径；推荐根路径设为备份根 `/115open/backup`，落地即 `/115open/backup/quantumark/config/quantumark-manifest.json`）。定义保留子树前缀 `reserved_subtree(root) = <root>/quantumark`：仅 root 直属首段 `quantumark` 保留，root 下更深层（如 `<root>/media/quantumark`）的普通目录不保留。旧路径 `<root>/_quantumark/manifest.json` 仅用于 legacy 回退与清理。不加配置项、不写死 `/115open`、不兼容未发布的 `<root>/quantumark-manifest.json`。
2. **写入**：`sync_to_destination` 不显式 `ensure_dir`，靠 `stage_upload` 在父目录缺失（`create_file` 返回 `NotFound`）时 `ensure_dir` 并重试；若回退后仍失败或错误不是 `NotFound` 未触发回退，则显式 `ensure_dir(<root>/quantumark/config)` 后重试上传一次；仍失败按现有同步失败路径告警/返回（不影响备份结果、不写冷却）。“目录已确保”标记随 `SyncRecord.remote_path` 或 root 变化失效，稳态零额外 `find`。`.bmpart`→校验→改名、`expect_existing`、失败清临时文件不变；同步后不残留 `.bmpart`。`quantumark` 已是文件时 `ensure_dir` 报“已存在但不是目录”，旧清单保留。
3. **保留子树隔离（必须，随 v5 同批）**：
   - a. `validate_remote_dir`（新建/编辑任务）及改目的地 root 保存前校验：`remote_dir` 等于或位于 `<root>/quantumark` 之下（边界安全判断 `p == r || p.starts_with(r + "/")`）拒绝并报“quantumark 是 QuantumArk 保留目录”；改 root 时检查该目的地存量任务，有落入禁区的拒绝并列出。`validate_remote_dir` 的裸 `starts_with` 统一改为边界安全判断；`path_within_root`、改 root 校验、`remap_remote_dir` 保护同用此判断。
   - b. 入站设备名 `quantumark` 拒绝（校验与创建/自动登记入口）；已有同名历史设备在上传阶段跳过并告警。
   - c. `adopt` 与 `restore_mirror` 扫描：任务目录覆盖保留路径时（`remote_dir == root`，即 root 是 `remote_dir` 的后代）跳过顶层 `quantumark` 目录（不进栈、不 `list_dir`、不下载、不回填索引）；历史任务 `remote_dir` 本身已在 `<root>/quantumark/` 内的整体跳过并告警。日志明确“已跳过 QuantumArk 保留目录 quantumark/”，恢复统计不计入。
   - d. mirror 候选/上传：目标路径相对 root 首段为 `quantumark` 的本地源文件跳过并告警（不覆盖云端清单），计入日志/统计，不能静默；入站同规则。
   - e. `scan_mysql_dump_versions`：`remote_dir == root` 时跳过顶层 `quantumark` 子目录。`archive`/dump 的文件名过滤不变。
   - f. `sync_delete` 与删除本地前对保留子树硬过滤（双保险）。
   - g. 手动浏览 `restore_browse_remote` 可显示 `<root>/quantumark/`，标 `reserved` 并提示勿改删。
   - h. 文案/文档：根路径占位“建议填备份根目录，如 `/115open/backup`（配置清单与所有备份都在这里）”；`quantumark/` 为保留目录勿放用户备份/勿改删；误删后点「同步清单」或下次同步自动重建。
4. **发现（零 `list_dir`，只 `stat`/读）**：`stat <root>/quantumark/config/quantumark-manifest.json` → 为文件则读；命中为目录、解析失败/版本不支持直接报错（`manifest_error` 非空），不回退。未命中 `stat <root>/_quantumark/manifest.json`（legacy，提示迁移）；改 root 后旧 `/115open/_quantumark/manifest.json` 在新 root 外不自动向上探测，`manifest_checked` 与未找到提示说明，并提示先填回旧 root 扫描或手动浏览（文案按 `manifest_checked` 推导；`/115open/backup` 是建议示例而非写死；「手动浏览云端目录」保持默认可见主按钮）。都不存在则 `manifest_found=false` + 已检查路径 + 手动浏览入口。`RiskControl`/`Permission` 立即中止原样上报（不写冷却）；`Transient` 重试一次后降级为“未找到 + 非空 `manifest_error`”。
5. **跳过/清理/迁移**：`sync_to_destination(force=false)` 仅在 `fingerprint` 相同、`SyncRecord.remote_path == 预期路径`、且云端文件存在（stat 命中）时跳过；无 `SyncRecord`（首次同步）直接上传；跳过判定 stat 遇 `NotFound` 才重传，风控/权限/网络只告警跳过、不重试、不写冷却、不影响备份；跳过不刷新 `synced_at`；force 始终重传。新路径写成功后更新 `SyncRecord.remote_path` 与清理状态（写失败不丢旧记录、不清理旧清单，下次同步重传并再试清理），再按旧 `SyncRecord.remote_path` 精确清理旧清单文件及其 `.bmpart`（旧 manifest 须为文件且能解析为合法清单才删；`.bmpart` 只 stat 存在即删；不可解析不删并提示手工删除；删失败/无权限只告警，界面原样回显旧路径与 CD2 错误）。自动同步不删目录；仅手动「同步清单」(force) 且“旧目录待清理”时：旧目录在当前 root 内才 `stat` 目录 + `list_dir` 恰好为空才 `delete`（非空/失败/遇风控只告警不冷却不继续）；旧目录在 root 外不列目录，提示手工删除完整路径（取自 `SyncRecord.remote_path` 旧值，不靠猜上一级）。文档保守顺序：先在旧 root「同步清单」→ 在目的地编辑页改 root 为 `/115open/backup` → 再「同步清单」→ 确认新文件存在 → 手工删除 `/115open/_quantumark/`；迁移前确认 `/115open/backup` 下无与旧清单任务同名不同用途目录。改 root 保存确认弹窗写明：新清单将写到 `<新root>/quantumark/config/quantumark-manifest.json`、旧清单（取 `SyncRecord.remote_path` 旧值）不会被自动删除、建议“先同步→改 root→再同步”，并显示当前任务 `remote_dir` 校验结果（通过/被拒列表）。
6. **换机 `remap_remote_dir` 保护（`manifest.rs:561-571`）**：`remote_dir` 已等于 `new_root` 或在其之下（边界安全判断）原样保留；`new_root` 是 `old_root` 后代且 `remote_dir` 在 `old_root` 下但不在 `new_root` 下则不改写，保留原值并列入导入 attention“远端目录不在新根路径下，请先把任务远端目录改到新根路径下再启用”（一键启用阻断项）；`restore_inspect` 对该情况的 `remote_exists` 用新 root 下 `stat` 结果给出。
7. **灾难恢复检查修复（同批）**：`fetch_manifest` 读取/解析失败（非 `RiskControl`/`Permission`）不再打穿 `restore_inspect`，返回 `manifest_found=false` + `manifest_error`，保留 `probe` 与手动浏览；逐任务扫描 `NotFound` 视为无版本，其它错误写 `scan_error`、`remote_exists=null`，遇 `RiskControl` 立即停止剩余任务并顶层 `scan_aborted=true`，不写冷却；返回 `manifest_path`、`manifest_source`（default/legacy）、`manifest_checked`、`manifest_error`、`scan_aborted`。
8. **恢复便利（向导仍是唯一入口：部署 → 打开网页 → 灾难恢复 → 填 CD2 地址 + 根路径 `/115open/backup` + Token → 扫描 → 勾选还原配置与数据 → 开始）**：列出待补凭据项（`has_mysql_password=false` 的连库导出任务及 `host`/`port`/`user` 与连接一致性、`.age` 需 age 私钥）；导入任务保持 `enabled=false`，完成页显式「核对后一键启用已还原任务」按钮：仅本次恢复记录实际创建的任务 ID、`attention` 为空（后端再校验源目录存在/无待补密码/远端目录在新 root 下）才进批量列表，其余单独列出逐个处理；只改 `enabled`、不触发运行、走全局串行队列并遵守冷却；不影响本地已有同名任务。README 醒目提示灾前另存管理员密码/获取设置码方法、CD2 Token、MySQL 密码、age 私钥；age 生成界面补“恢复时需要该私钥”。
9. **UI/文档同步**：`app.js:1807/1812/1826/2143-2145/2864` 硬编码路径改动态；目的地列表显示清单路径与保留目录提示；未找到提示渲染 `manifest_checked`+`manifest_error`+手动浏览+改根路径提示；同步 README、AGENTS.md、CLAUDE.md、`api.rs:2067/2279` 注释、`src/manifest.rs` 测试断言（含 `quantumark/config/quantumark-manifest.json` 与 legacy）；回滚注意（旧版只认 `_quantumark/manifest.json`，回滚前先手动同步或备份清单）。上线前实机自检覆盖：`quantumark/config` 目录不存在时首次上传自动建两级目录、目录已存在时零额外 `find`、`.bmpart`/改名/读回/删除正常。
10. **测试（离线，`FakeDest` 增 `stat_calls`/`read_calls`/`ensure_dir_calls`/`downloads` 与按路径注入 `RiskControl`/`Permission`、模拟父目录缺失 NotFound 两种模式，固定目录枚举顺序）**：见草案 v5 第 10 条全部条目（新路径同步、目录缺失回退与失败重试、目录已存在 `ensure_dir_calls==0`、`list_count()==0`、无 `.bmpart`、误删重建、跳过判定错误分类、跳过不刷新 `synced_at`、force 重传、命中目录报错、`expect_existing` 覆盖、legacy 回退、两处取新、损坏不回退、`Transient` 两分支、指纹不变路径变重传、写失败不更新 `SyncRecord.remote_path` 也不清理旧清单（下次同步重试）、旧路径 root 内/外清理、手动空目录才删、发现零 `list_dir`、`restore_inspect` 坏清单降级与风控中止、`validate_remote_dir` 禁区与边界、改 root 保存校验、入站设备名拒绝、`adopt`/`restore_mirror` 跳过保留目录及日志/统计、mirror 上传跳过保留路径、`sync_delete` 不删保留子树、`scan_mysql_dump_versions` 不列 `quantumark`、`remap_remote_dir` 保护与 `remote_exists`、恢复完成页字段）。

## Minutes

### Round 1–3 — 根目录太乱
- 存储主张隐藏目录 `.quantumark/manifest.json` + `manifest_parent`；恢复风控主张隐藏单文件 `.quantumark.json`；产品主张可见目录 `quantumark-config/` + 全局环境变量。风控指出 `restore_inspect` 扫描吞错与清单失败阻断。v1（隐藏目录 + parent + 灾恢一次 `list_dir` + 两处修复）三方 APPROVE。

### Round 4–5 — 追加目标：方便恢复
- 核实无 CD2 连接环境变量，反对 Token 入环境变量与启动自动导入，保持恢复向导为唯一入口；把“默认路径由 root 推导、零扫描发现”升为硬要求，撤 `manifest_parent` 与目录扫描；补恢复完成页待补凭据与「核对后一键启用」。v2 三方 APPROVE。

### Round 6–8 — 否决隐藏文件
- 候选比较后收敛 `<root>/quantumark-manifest.json` 单文件（无隐藏/下划线前缀、可见自解释）；否决目录形态、裸名、中文名。v3 三方 APPROVE。

### Round 9–10 — 指定备份根 `/115open/backup`
- 核实目的地 root=`/115open`、任务 remote_dir=`/115open/backup`。选方案 B：清单路径由 root 推导，推荐 root 设为 `/115open/backup`；修复 `remap_remote_dir` 把 `/115open/backup` 误拼为 `/115open/backup/backup` 的问题；补改 root 校验与迁移清理。v4 三方 APPROVE。

### Round 11–12 — 指定 `/115open/backup/quantumark/config/quantumark-manifest.json`
- 三方核对 `stage_upload` 父目录缺失 `NotFound` 才 `ensure_dir`、`ensure_dir` 递归建目录；选 (b) 不显式 `ensure_dir`，附失败显式 `ensure_dir` 重试一次兜底。
- 发现关键交互风险：现有 17/18 两个 mirror 任务 remote_dir=`/115open/backup` 等于新 root，清单落在其内。恢复风控列出全量风险：`adopt` 递归列进、mirror 上传覆盖、`sync_delete` 索引污染、`restore_mirror` 下载回填索引、`scan_mysql_dump_versions` 把 `quantumark` 当数据库目录多列一次、入站设备名 `quantumark` 撞名。产品初只主张排除 `config/` 子树，交叉质询后同意整棵 `<root>/quantumark/` 排除（用户放 `quantumark/` 的是程序自己的东西）；三方同意 ①–⑤ 强制约束与测试全部进入 v5，写入失败兜底定为显式 `ensure_dir` 重试一次。

### Round 13 — 草案 v5 表决
- 表决结果：**存储与兼容性工程师 APPROVE · 恢复与风控工程师 APPROVE · 产品/文档与迁移工程师 APPROVE**，无 VETO。
- 并入的次要建议：只保留 `remote_dir == root` 判定避免与 root 外任务校验矛盾；“目录已确保”标记随 `SyncRecord.remote_path`/root 变化失效；无 `SyncRecord` 首次同步直接上传；跳过判定 stat 遇风控不重试不冷却；`adopt`/`restore_mirror` 跳过保留目录时日志明确、统计不计入；`restore_inspect` 对不在新 root 下的任务用新 root `stat` 给出 `remote_exists`；写失败不清理旧清单且下次重试；界面清理提示用 `SyncRecord.remote_path` 旧值回显完整路径与错误；改 root 保存确认弹窗内容；未找到提示的改根路径为建议示例且「手动浏览」保持主按钮。
