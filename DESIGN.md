---
version: alpha
name: QuantumArk-A
description: QuantumArk 自托管备份控制台「Linear 精密分层」设计系统（中文运维桌面端专用，非营销页模板）。
colors:
  canvas: '#0f1013'
  surface-1: '#141519'
  surface-2: '#1a1b21'
  surface-3: '#22232b'
  text-primary: '#eceef2'
  text-secondary: '#b9bcc6'
  text-muted: '#9498a5'
  accent-text: '#9aa2f0'
  accent-soft: '#222644'
  primary: '#5a64d6'
  accent-solid-hover: '#4f59cc'
  on-accent: '#ffffff'
  ok: '#5cd6a0'
  ok-bg: '#122820'
  warn: '#e6b450'
  warn-bg: '#2c2414'
  bad: '#f07882'
  bad-bg: '#30191d'
  info: '#9aa2f0'
  info-bg: '#222644'
  neutral-bg: '#1e1f26'
  log-bg: '#101115'
typography:
  h1:
    fontFamily: '"Inter", "Segoe UI", "Cantarell", -apple-system, BlinkMacSystemFont, "PingFang SC", "Microsoft YaHei", "Noto Sans CJK SC", "Droid Sans Fallback", sans-serif'
    fontSize: 24px
    fontWeight: 600
    lineHeight: 1.3
    letterSpacing: 0px
  h2:
    fontFamily: '"Inter", "Segoe UI", "Cantarell", -apple-system, BlinkMacSystemFont, "PingFang SC", "Microsoft YaHei", "Noto Sans CJK SC", "Droid Sans Fallback", sans-serif'
    fontSize: 15px
    fontWeight: 600
    lineHeight: 1.5
    letterSpacing: 0px
  body:
    fontFamily: '"Inter", "Segoe UI", "Cantarell", -apple-system, BlinkMacSystemFont, "PingFang SC", "Microsoft YaHei", "Noto Sans CJK SC", "Droid Sans Fallback", sans-serif'
    fontSize: 14px
    fontWeight: 400
    lineHeight: 1.55
    letterSpacing: 0px
  label:
    fontFamily: '"Inter", "Segoe UI", "Cantarell", -apple-system, BlinkMacSystemFont, "PingFang SC", "Microsoft YaHei", "Noto Sans CJK SC", "Droid Sans Fallback", sans-serif'
    fontSize: 13px
    fontWeight: 500
    lineHeight: 1.5
    letterSpacing: 0px
  caption:
    fontFamily: '"Inter", "Segoe UI", "Cantarell", -apple-system, BlinkMacSystemFont, "PingFang SC", "Microsoft YaHei", "Noto Sans CJK SC", "Droid Sans Fallback", sans-serif'
    fontSize: 12px
    fontWeight: 400
    lineHeight: 1.5
    letterSpacing: 0px
  num:
    fontFamily: '"JetBrains Mono", "SFMono-Regular", "Noto Sans Mono", "Noto Mono", ui-monospace, Menlo, Consolas, "Droid Sans Fallback", monospace'
    fontSize: 13px
    fontWeight: 500
    lineHeight: 1.5
    letterSpacing: 0px
  kpi:
    fontFamily: '"JetBrains Mono", "SFMono-Regular", "Noto Sans Mono", "Noto Mono", ui-monospace, Menlo, Consolas, "Droid Sans Fallback", monospace'
    fontSize: 28px
    fontWeight: 600
    lineHeight: 1.15
    letterSpacing: -0.5px
  log:
    fontFamily: '"JetBrains Mono", "SFMono-Regular", "Noto Sans Mono", "Noto Mono", ui-monospace, Menlo, Consolas, "Droid Sans Fallback", monospace'
    fontSize: 13px
    fontWeight: 400
    lineHeight: 1.6
    letterSpacing: 0px
  eyebrow:
    fontFamily: '"JetBrains Mono", "SFMono-Regular", "Noto Sans Mono", "Noto Mono", ui-monospace, Menlo, Consolas, "Droid Sans Fallback", monospace'
    fontSize: 12px
    fontWeight: 500
    lineHeight: 1.5
    letterSpacing: 1px
rounded:
  sm: 4px
  md: 6px
  lg: 8px
  pill: 999px
  badge: 999px
  full: 999px
spacing:
  xs: 4px
  sm: 8px
  md: 12px
  lg: 16px
  xl: 24px
  control-height: 32px
  row-padding: 10px
components:
  button-primary:
    backgroundColor: '{colors.primary}'
    textColor: '{colors.on-accent}'
    typography: '{typography.label}'
    rounded: '{rounded.md}'
    padding: 0px 13px
    height: '{spacing.control-height}'
  button-primary-hover:
    backgroundColor: '{colors.accent-solid-hover}'
    textColor: '{colors.on-accent}'
    rounded: '{rounded.md}'
  button-secondary:
    backgroundColor: '{colors.surface-2}'
    textColor: '{colors.text-primary}'
    typography: '{typography.label}'
    rounded: '{rounded.md}'
    height: '{spacing.control-height}'
  button-ghost:
    backgroundColor: '{colors.surface-1}'
    textColor: '{colors.text-secondary}'
    typography: '{typography.label}'
    rounded: '{rounded.sm}'
  text-link:
    backgroundColor: '{colors.canvas}'
    textColor: '{colors.text-primary}'
    typography: '{typography.body}'
  panel:
    backgroundColor: '{colors.surface-1}'
    textColor: '{colors.text-primary}'
    typography: '{typography.body}'
    rounded: '{rounded.lg}'
    padding: '{spacing.lg}'
  panel-inset:
    backgroundColor: '{colors.surface-2}'
    textColor: '{colors.text-secondary}'
    typography: '{typography.label}'
    rounded: '{rounded.md}'
    padding: '{spacing.md}'
  surface-hover:
    backgroundColor: '{colors.surface-3}'
    textColor: '{colors.text-primary}'
    rounded: '{rounded.sm}'
    height: '{spacing.control-height}'
  nav-item:
    backgroundColor: '{colors.surface-1}'
    textColor: '{colors.text-secondary}'
    typography: '{typography.label}'
    rounded: '{rounded.md}'
    padding: '{spacing.md}'
  nav-item-active:
    backgroundColor: '{colors.accent-soft}'
    textColor: '{colors.accent-text}'
    typography: '{typography.label}'
    rounded: '{rounded.md}'
  page-heading:
    backgroundColor: '{colors.canvas}'
    textColor: '{colors.text-primary}'
    typography: '{typography.h1}'
    rounded: '{rounded.lg}'
  section-heading:
    backgroundColor: '{colors.surface-1}'
    textColor: '{colors.text-primary}'
    typography: '{typography.h2}'
    rounded: '{rounded.lg}'
  kpi-card:
    backgroundColor: '{colors.surface-1}'
    textColor: '{colors.text-primary}'
    typography: '{typography.kpi}'
    rounded: '{rounded.lg}'
    padding: '{spacing.lg}'
  eyebrow-label:
    backgroundColor: '{colors.canvas}'
    textColor: '{colors.text-muted}'
    typography: '{typography.eyebrow}'
    rounded: '{rounded.sm}'
  caption-text:
    backgroundColor: '{colors.surface-1}'
    textColor: '{colors.text-muted}'
    typography: '{typography.caption}'
    rounded: '{rounded.sm}'
  mono-number:
    backgroundColor: '{colors.surface-1}'
    textColor: '{colors.text-primary}'
    typography: '{typography.num}'
    rounded: '{rounded.sm}'
    padding: '{spacing.row-padding}'
  text-input:
    backgroundColor: '{colors.surface-2}'
    textColor: '{colors.text-primary}'
    typography: '{typography.label}'
    rounded: '{rounded.sm}'
    height: '{spacing.control-height}'
    padding: '{spacing.md}'
  table-header:
    backgroundColor: '{colors.surface-1}'
    textColor: '{colors.text-muted}'
    typography: '{typography.caption}'
    rounded: '{rounded.sm}'
    padding: '{spacing.row-padding}'
  badge-ok:
    backgroundColor: '{colors.ok-bg}'
    textColor: '{colors.ok}'
    typography: '{typography.caption}'
    rounded: '{rounded.badge}'
  badge-warn:
    backgroundColor: '{colors.warn-bg}'
    textColor: '{colors.warn}'
    typography: '{typography.caption}'
    rounded: '{rounded.pill}'
  badge-bad:
    backgroundColor: '{colors.bad-bg}'
    textColor: '{colors.bad}'
    typography: '{typography.caption}'
    rounded: '{rounded.badge}'
  badge-run:
    backgroundColor: '{colors.info-bg}'
    textColor: '{colors.info}'
    typography: '{typography.caption}'
    rounded: '{rounded.badge}'
  badge-neutral:
    backgroundColor: '{colors.neutral-bg}'
    textColor: '{colors.text-secondary}'
    typography: '{typography.caption}'
    rounded: '{rounded.badge}'
  log-terminal:
    backgroundColor: '{colors.log-bg}'
    textColor: '{colors.text-primary}'
    typography: '{typography.log}'
    rounded: '{rounded.md}'
    padding: '{spacing.lg}'
  progress-fill:
    backgroundColor: '{colors.primary}'
    textColor: '{colors.on-accent}'
    typography: '{typography.caption}'
    rounded: '{rounded.full}'
    size: 4px
    height: 4px
    width: 64px
  overlay-dialog:
    backgroundColor: '{colors.surface-1}'
    textColor: '{colors.text-primary}'
    typography: '{typography.body}'
    rounded: '{rounded.lg}'
    padding: '{spacing.xl}'
---

## Overview

以近黑冷灰画布与四级面板阶梯（canvas → s1 → s2 → s3）承载信息层级，主色薰衣草蓝紫只用于主行动、选中导航与运行进度，不做大面积铺色。整体克制、低噪音，适合长时间盯盘的运维场景。

本系统服务于自托管备份管理器 QuantumArk（Rust 单二进制 + 内嵌纯静态 HTML/CSS/JS），面向桌面运维人员。核心设计目标是：**高信息密度下的可扫读性、备份状态一眼可辨、危险操作有清晰护栏**。所有指标与示例数据在界面中均应可区分是否为实时数据。

- **产品管线**：设备 → fnOS 投递中转 → CD2 gRPC → 115；界面术语统一使用「目的地 / CD2 根路径 / 串行队列 / 风控冷却 / 投递中转」。
- **适用范围**：仅面向桌面浏览器（推荐基准宽度 1440px，兼容 1280px 桌面宽度）。

## Colors

颜色按四层职责分配：**中性层（70–90% 像素）→ 唯一主色（5–10%）→ 语义状态色（0–5%）→ 效果色（<1%，本项目不用装饰渐变）**。

- **主色纪律**：`primary` 仅用于主按钮填充与进度条主段；`accent-text` 用于选中导航文字与焦点环；普通表格链接使用正文色加下划线（悬浮时），不与主按钮争抢视觉权重。
- **状态色三件套**：每种状态固定「前景字色 + 深底背景色 + 同色系描边色」，任何页面对同一业务状态必须使用同一套 token：
  - `ok`：运行成功、设备在线、检查通过、无风控冷却。
  - `warn`：部分失败、超过 7 天未成功（超期）、覆盖前保留 `.qm-bak` 等需人工留意项。
  - `bad`：运行失败、落盘路径校验不通过、高危删除确认。
  - `info`：运行中、排队/进行中提示；`muted`（`neutral-bg` + `text-secondary`）用于已停用、离线、已取消、空跑等中性状态。
- **对比度硬指标**：所有正文与 12–14px 控件文字在其背景上对比度必须 **≥ 4.5:1**；图标与焦点指示 ≥ 3:1。禁止直接照搬品牌原色而忽视白字对比度（如浅色底配白字）。
- 所有颜色只允许写在 CSS `:root` 或主题选择器中，组件 CSS 与 HTML 内联属性只引用 `var(--*)`。

## Typography

- **双字体分工**：正文、中文标题与按钮统一使用无衬线栈 `"Inter"` 与系统中文字体；`mono` 仅用于文件路径、容量/速率/百分比数字、时间戳、cron 表达式、批次号、英文微标签与日志。
- **中文排版铁律**：中文标题、正文、按钮、表格单元格一律 `letter-spacing: 0`；禁止把英文负字距套到中文正文或按钮上。仅英文全大写 eyebrow 使用 `+0.08em` 正字距。
- **数字对齐**：所有表格中的大小、文件数、耗时、速率列右对齐，并开启 `font-variant-numeric: tabular-nums`，保证纵向比对与刷新时不抖动。
- **字阶收敛**：全站只用本表 9 个层级（12 / 13 / 14 / 15 / 24 / 28px），禁止新增 `13.5px`、`19px` 等临时值。字重只用 400（正文）、500（标签强调）、600（标题与主按钮）三档。
- 日志正文 13px、行高 1.6；每行由「等宽行号 + 等宽时间戳 + 固定宽级别标签 + 消息正文」组成。

## Layout

- **桌面骨架**：固定左侧导航栏 + 顶部粘性状态栏（含 CD2 连通状态、面包屑、刷新与退出）+ 独立滚动主内容区。
- **不新增移动端规则**：本项目不做手机端适配。禁止新增 `@media (max-width: ...)`、窄屏字号缩小或触控点距放大规则；存量窄屏媒体查询保留不专门清理。
- **间距与高度**：采用 4px 基准网格（4 / 8 / 12 / 16 / 24px）；常规控件与输入框高度 `32px`，紧凑行内按钮最小高度 `28px`，表格行内边距上下 `10px`。
- **信息层级优先于卡片堆叠**：同组信息靠接近性分组（组内 8–12px、组间 16–24px），不要用「卡片套卡片」。KPI 与状态总览保持紧凑，不为装饰留白堆砌大面积空卡片。
- **容器角色**：
  - 仪表盘：全局串行队列/冷却状态条在最上方，其次是 KPI，再下为主从双栏（左任务表与调度预览，右两段传输、容量压缩与 7 天趋势）。
  - 运行记录：状态/任务过滤与空跑折叠工具条 → 紧凑批次表 → 下方全宽日志终端，点击行即联动切换日志，不跳转丢上下文。
  - 灾难恢复：横向 5 步步骤条 + 左侧当前步骤配置区 + 右侧 `position: sticky` 恢复摘要卡（实时汇总范围、大小、落盘路径与冲突策略）。

## Elevation & Depth

- 暗色主题不使用发光外阴影或大面积毛玻璃模糊（避免 `backdrop-filter`）。
- 依靠表面明度差与 1px hairline 区分层级，阴影极轻，仅浮层使用。圆角以 6px 为主，徽章使用胶囊形。
- 表格内的路径使用等宽小号字，超长时省略号截断必须同时提供 `title` 悬浮全文；日志消息正文使用 `overflow-wrap: anywhere` 并禁用 `word-break: break-all`，避免把英文文件名、哈希和错误码从词中间硬切断。

## Shapes

- 形状语言统一由 `rounded.*` token 驱动，**禁止在 CSS 里写死 `border-radius: 4px` 绕过主题变量**（旧版曾因变量 0 次引用导致主题切换圆角残留）。
- 进度条轨道与填充使用统一圆角 token；状态圆点/方块保持同一视觉比例，不混用大小悬殊的图标。

## Motion & Micro-interaction

- **只给状态变化做动效**：hover、选中、开关切换、Toast 进出使用 `120–150ms` 的 `cubic-bezier(0.2, 0, 0, 1)`，只过渡 `opacity`、`transform`、`background-color`、`border-color`。
- **禁止无限循环的装饰动画**与页面入场弹跳；加载旋转图标仅在用户主动触发请求后的 pending 期间短暂出现，且请求必须有超时。
- 必须保留 `@media (prefers-reduced-motion: reduce)` 并关闭全部过渡与动画。
- **轮询无闪烁**：后台定时轮询只更新局部状态区域，不重建正在编辑的表单 DOM、不抢输入框焦点、不改变用户当前滚动位置。

## Voice & Content Strategy

- 界面文案、错误信息、注释统一中文；批次号、路径、协议名、配置键名保留原文并放入等宽字体。
- 错误文案遵循三段式：**发生了什么 → 已知原因 → 用户可以做什么**。例如「2 个源文件读取失败，其余 1,204 个已打包上传；修正文件权限后下次运行会自动补传」。
- 凭据（CD2 令牌、管理员密码、age 私钥）在界面上只显示「已保存 · 末 4 位」，绝不回显完整明文，也不在复制日志或预览摘要中泄露。
- 统计口径写清楚：容量统计注明「按本地 files 索引，不列云端目录」；日志面板注明「读取本地日志文件，不访问 115」；演示数据标注「演示数据」。

## Components

- **按钮**：每屏最多一个实心主 CTA（`button-primary`）。次级操作使用描边 `button-secondary`，表格行内次要操作使用 `button-ghost`。用户主动提交后进入 `submitted-pending`：按钮禁用并显示旋转图标与进行中文案，防止重复触发备份或自检。
- **徽章与状态**：统一由状态映射函数输出「小图标或方块点 + 中文标签」，不只靠颜色传达成败（图标 + 文字 + 颜色三编码）。冷却态、排队态与部分失败态必须与成功态视觉明确区分。
- **表格**：表头使用 `caption` 层级，数字列右对齐；当前选中查看日志的行使用抬升一档的 `surface-3` 背景并在首列内侧加 2px 主色标记。空跑记录折叠时保留「0 B · 空跑」语义，不删除数据库真实历史。
- **日志终端**：级别标签固定宽度（INFO / OK / WARN / ERROR），`WARN` 行与 `ERROR` 行给极浅底色增强扫读；提供「全部级别 / 仅警告与错误」过滤、「自动滚动」开关与「复制日志」按钮；过滤无结果时显示带「显示全部级别」按钮的空态而非空白框。
- **表单与校验**：输入框必须关联 `<label for>` 与 `aria-describedby` 帮助文案；文本路径类输入**在 blur 时校验**，出现错误时显示红边 + 字段下方 `role="alert"` 错误信息（并置 `aria-invalid="true"`），用户继续输入一旦合法立即清除错误。落盘目录必须位于 `/restore/` 子目录内且不得含 `..` 越界段。
- **弹窗与反馈**：轻量确认与二次确认使用原生 `<dialog>`（支持 ESC 关闭），危险确认主按钮在确认前复述落盘路径与冲突策略。Toast 固定在右下角、深色底 + 左侧状态色条、`role="status"`，错误/成功使用不同类型图标与色彩，不再全局一种白底样式。
- **列表五态**：数据面板需考虑加载中、首次为空（含一句说明和主行动）、错误（原因 + 重试按钮且保留输入）、正常有数据、极端长路径/大量行五种状态。

## Do's and Don'ts

### Do
- 改 `src/web/ui/` 前先读本文件与 `AGENTS.md`；新增样式优先扩展 `:root` token 与公共类。
- 使用 HTML `data-act` 事件委托或 DOM 属性绑定处理事件；图标统一用 `currentColor` 的 monoline 内联 SVG。
- 复用现有导航项名称、`id` 和测试断言依赖的文案（如「容量分布」「超过 7 天未成功」「部分失败」），修改结构后运行 `node --test scripts/test_ui.mjs`。
- 因为静态文件经 `include_str!` 内嵌，改完 `style.css` / `app.js` 后必须重新 `cargo build` 并启动隔离临时实例（`mktemp -d` 作为 `QM_DATA_DIR`，非 8790 端口）在桌面宽度下截图验收。

### Don't
- 不要新增内联 `<script>` 或 HTML `onclick="..."` 属性（CSP 为 `script-src 'self'`）；在收紧 CSP 去掉 `style-src 'unsafe-inline'` 之前，也不要承诺内联 `style` 已彻底移除。
- 不要新增移动端断点或缩小字号适配窄屏，不要从营销页 DESIGN.md 照搬 hero 大图、64–112px 标题、96px 段落留白或商业付费字体。
- 不要给备份任务新增自动扫描远端目录的逻辑，也不要为了做「实时云端容量图表」去调用远端列目录接口（列目录配额最贵，`770004` 会触发风控）。
- 不要引入前端框架、构建步骤、外部字体 CDN 或直连 115 的通道。
- 不要擅自部署、重启容器或改动仓库 `./data`（一次部署授权仅限当次明确请求的变更）。
