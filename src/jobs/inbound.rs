// 多设备入站（投递队列）的纯逻辑：候选过滤、单轮预算与游标、设备规划、磁盘受压判断。
//
// 这里不做任何 IO、不碰 Destination——好让规则能被离线单测覆盖。真正的执行顺序在
// `mirror::run` 里，删除账本与失败隔离落在 `Store`。

use std::collections::{HashMap, HashSet};

use crate::model::{InboundFailureRow, InboundOptions};
use crate::store::now;

use super::LocalFile;

/// 刚粘贴/刚写完的文件先跳过：Finder 直接粘贴不是原子写，复制途中就能被扫到。
///
/// 自有客户端（`qm_push.py`）是 `.part` → `rename` 的原子写，且保留源文件 mtime，
/// 这里基本不会命中。用固定的 120 秒而不是配置项：这是一个安全垫，不是调参项。
const SETTLE_SECONDS: i64 = 120;

/// 客户端自己的半成品后缀，永不进入候选（不依赖用户是否配了排除规则）。
const PARTIAL_SUFFIXES: [&str; 2] = [".part", ".tmp"];

/// 一台设备的本轮规划。
#[derive(Clone, Debug, Default)]
pub struct DevicePlan {
    pub name: String,
    pub files: usize,
    pub bytes: u64,
}

/// 一轮的候选规划结果。
#[derive(Clone, Debug, Default)]
pub struct RoundPlan {
    /// 按设备轮询、设备内按 (mtime, rel) 排序的待传文件下标
    pub order: Vec<usize>,
    pub devices: Vec<DevicePlan>,
    /// 本轮字节预算是否截断了候选
    pub truncated: bool,
    /// 下轮继续用的游标：`mtime_ns:rel`
    pub next_cursor: Option<String>,
    /// 队列积压（全部候选）的文件数与字节数
    pub backlog_files: u64,
    pub backlog_bytes: u64,
}

/// 游标编码：`mtime_ns:rel`。
pub fn encode_cursor(mtime_ns: i64, rel: &str) -> String {
    format!("{mtime_ns}:{rel}")
}

pub fn decode_cursor(cursor: &str) -> Option<(i64, String)> {
    let (ts, rel) = cursor.split_once(':')?;
    Some((ts.parse().ok()?, rel.to_string()))
}

pub fn is_partial(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    PARTIAL_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}

/// 这个文件是否应该在本轮跳过（返回原因给日志用）。
pub fn skip_reason(f: &LocalFile, now_s: i64) -> Option<&'static str> {
    if is_partial(&f.rel) {
        return Some("客户端半成品（.part/.tmp）");
    }
    // 负年龄（客户端时钟偏快、mtime 在未来）按「已落定」放行：
    // 否则那台设备的新文件会被永久静默跳过。
    let age = now_s.saturating_sub(f.mtime_ns.div_euclid(1_000_000_000));
    if age >= 0 && age < SETTLE_SECONDS {
        return Some("刚写入不久，下一轮再传");
    }
    None
}

/// 隔离是否仍需生效：内容没变就继续跳过，变了就自动放行。
pub fn still_quarantined(row: &InboundFailureRow, f: &LocalFile) -> bool {
    row.quarantined && row.last_size == f.size && row.last_mtime_ns == f.mtime_ns
}

/// 过滤出本轮可传的文件（已排除半成品、静置中、仍在隔离的文件）。
///
/// 返回 `(可传下标, 因隔离跳过的个数)`。
pub fn pick_candidates(
    files: &[LocalFile],
    failures: &HashMap<String, InboundFailureRow>,
    now_s: i64,
) -> (Vec<usize>, u64) {
    let mut out = Vec::new();
    let mut quarantined = 0u64;
    for (idx, f) in files.iter().enumerate() {
        if skip_reason(f, now_s).is_some() {
            continue;
        }
        if failures
            .get(&f.rel)
            .is_some_and(|row| still_quarantined(row, f))
        {
            quarantined += 1;
            continue;
        }
        out.push(idx);
    }
    (out, quarantined)
}

/// 按设备轮询分配单轮预算。保留旧版游标格式，只使用上次入选路径的设备名。
pub fn plan_round(
    files: &[LocalFile],
    candidates: &[usize],
    budget_bytes: u64,
    cursor: Option<&str>,
) -> RoundPlan {
    let mut plan = RoundPlan::default();
    plan.backlog_files = candidates.len() as u64;
    plan.backlog_bytes = candidates
        .iter()
        .map(|&i| files[i].size.max(0) as u64)
        .sum();

    let mut sorted: Vec<usize> = candidates.to_vec();
    sorted.sort_by(|&a, &b| {
        (files[a].mtime_ns, files[a].rel.as_str()).cmp(&(files[b].mtime_ns, files[b].rel.as_str()))
    });

    // 每台设备每次取一个文件，设备内部保留最老优先。预算不足时下轮从
    // 被截断的设备开始，避免一台设备的大量旧文件长期占满预算。
    let mut queues = std::collections::BTreeMap::new();
    for i in sorted {
        queues.entry(device_key(&files[i].rel))
            .or_insert_with(std::collections::VecDeque::new)
            .push_back(i);
    }
    let mut active: std::collections::VecDeque<_> = queues.into_iter().collect();
    if let Some((_, last)) = cursor.and_then(decode_cursor) {
        let device = device_key(&last);
        let offset = active.iter().take_while(|(d, _)| d <= &device).count();
        active.rotate_left(offset);
    }
    let mut totals = std::collections::BTreeMap::new();
    let mut used = 0u64;
    while let Some((name, mut queue)) = active.pop_front() {
        let i = queue.pop_front().expect("活跃设备至少有一个候选");
        let size = files[i].size.max(0) as u64;
        if budget_bytes > 0 && used > 0 && used.saturating_add(size) > budget_bytes {
            plan.truncated = true;
            // 已耗尽的设备可能不再出现在下轮列表里，直接记下一个设备的前驱。
            let last = &files[*plan.order.last().unwrap()];
            plan.next_cursor = Some(encode_cursor(last.mtime_ns, &last.rel));
            break;
        }
        used = used.saturating_add(size);
        plan.order.push(i);
        let total = totals.entry(name.clone()).or_insert_with(|| DevicePlan {
            name: name.clone(),
            ..Default::default()
        });
        total.files += 1;
        total.bytes += size;
        if !queue.is_empty() {
            active.push_back((name, queue));
        }
    }
    plan.devices = totals.into_values().collect();
    plan
}

/// 设备名：相对路径首段；根目录下的散文件归到 `""`（调用方按未知处理）。
pub fn device_key(rel: &str) -> String {
    crate::model::device_of(rel)
        .map(str::to_string)
        .unwrap_or_default()
}

/// 设备根下的零字节容量标记。时间戳仅用于区分批次，不依赖客户端时钟。
#[derive(Debug)]
pub struct CapacityReport {
    pub device: String,
    pub bytes: i64,
    pub files: i64,
    pub stamp: i64,
    pub marker: LocalFile,
}

impl CapacityReport {
    pub fn parse(device: &str, name: &str, marker: LocalFile) -> Option<Self> {
        validate_device_name(device).ok()?;
        let body = name.strip_prefix(".qm-capacity-v1-")?.strip_suffix(".tmp")?;
        let mut parts = body.split('-');
        let mut number = || {
            let part = parts.next()?;
            if !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse::<i64>().ok()
        };
        let stamp = number()?;
        let bytes = number()?;
        let files = number()?;
        if parts.next().is_some() || marker.size != 0 || (files == 0 && bytes != 0) {
            return None;
        }
        Some(Self { device: device.to_owned(), bytes, files, stamp, marker })
    }
}

/// 入站目录里出现过的设备（按目录名，不含根散文件）。
pub fn seen_devices(files: &[LocalFile]) -> HashSet<String> {
    files
        .iter()
        .filter_map(|f| crate::model::device_of(&f.rel))
        .map(str::to_string)
        .collect()
}

/// 磁盘受压判断：剩余可用空间低于保留值时进入受压。
pub fn is_pressured(reserve_bytes: u64, free_bytes: Option<u64>) -> bool {
    match free_bytes {
        Some(free) => free <= reserve_bytes,
        // 取不到磁盘信息时不误报受压，按正常策略走
        None => false,
    }
}

/// 受压时的单批大小（不影响 `Policy::upload_batch` 本身，只在本次运行内生效）。
pub fn effective_batch(opts: &InboundOptions, policy_batch: u64, pressured: bool) -> u64 {
    if pressured {
        opts.pressure_batch.clamp(1, 512)
    } else {
        policy_batch.clamp(1, 512)
    }
}

/// 本轮预算：受压时取消上限（要尽快排空队列，释放磁盘）。
pub fn effective_budget(opts: &InboundOptions, pressured: bool) -> u64 {
    if pressured { 0 } else { opts.budget_bytes }
}

/// 查询某个目录所在文件系统的可用字节数（查不到返回 `None`）。
///
/// 用 `statvfs` 的 `f_bavail`（非特权用户可用块）× `f_frsize`，口径与 `df` 的 Avail 一致。
pub fn free_bytes_of(path: &str) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let c_path = CString::new(path).ok()?;
        // SAFETY: statvfs 只写我们提供的结构体；c_path 已保证无内嵌 NUL 且存活到调用结束。
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        let block = stat.f_frsize.max(1) as u64;
        Some((stat.f_bavail as u64).saturating_mul(block))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// 当前时间（秒），方便测试替换。
pub fn now_secs() -> i64 {
    now()
}

// ---------- 多根目录转移脚本（“转移计划”） ----------
//
// 一台设备上常有多棵互不相干的目录树（例如 /user/file1/file2/file3 与 /user/code），
// 而 qm_push.py 默认只按源目录名摊平到共享里，层级就丢了。这里不预建目录（入站队列每轮
// 都会被 prune_empty_dirs 清空），也不生成可执行文件——只把“每个源映射到哪个 --subdir”
// 算清楚，渲染成一段可以复制到客户端执行的 sh。客户端路径不落库、不进 options、不上云端
// 清单（manifest 会把 options 原样写进 115）。

/// 一次计划最多接受多少个源目录。
pub const MAX_PLAN_SOURCES: usize = 20;
/// 单个源路径的最大字节数。
pub const MAX_PLAN_PATH_BYTES: usize = 1024;
/// 单个路径段的最大字节数。
pub const MAX_PLAN_SEGMENT_BYTES: usize = 255;
/// 一次计划里所有源路径合计的最大字节数。
pub const MAX_PLAN_TOTAL_BYTES: usize = 8 * 1024;
/// 客户端共享挂载点的默认值（服务端不知道真实挂载点，界面里可改）。
pub const DEFAULT_PLAN_MOUNT: &str = "/mnt/quantumark-inbox";

/// 设备名必须能被 `qm_push.py` 接受（`CLIENT_RE = ^[A-Za-z0-9._-]+$`）。
///
/// **不 sanitize**：静默改名会改变设备身份（首段目录名），删除归属也随之改变。
pub fn validate_device_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("设备名不能为空".into());
    }
    if name.len() > 64 {
        return Err("设备名不能超过 64 字节".into());
    }
    if name == "." || name == ".." {
        return Err("设备名不能是 . 或 ..".into());
    }
    if name == crate::manifest::RESERVED_DIR_NAME {
        return Err("设备名 quantumark 是 QuantumArk 保留目录名，请换一个名称".into());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("设备名只能包含字母、数字、点、下划线、短横线（与 qm_push.py 一致）".into());
    }
    Ok(())
}

/// 把一行输入规范成 POSIX 绝对路径。`label` 只用于错误信息。
fn normalize_abs_input(line: &str, label: &str) -> Result<String, String> {
    // 先去掉首尾空白/CRLF/BOM，再剥成对的双引号（资源管理器“复制为路径”会带）。
    // 类型判断（~、盘符、相对路径）在清理之后做，避免 `"D:\x"` 这种带引号形式漏过。
    let mut text = line.trim().trim_matches('\u{feff}').trim();
    if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        text = text[1..text.len() - 1].trim();
    }
    if text.is_empty() {
        return Err(format!("{label}为空"));
    }
    // 内部的换行/制表符不能留：它们会打断一行命令。
    if text.chars().any(char::is_control) {
        return Err(format!("{label}含控制字符（换行、制表符等）"));
    }
    if text.contains('\\') {
        return Err(format!(
            "{label}必须是 POSIX 路径（不能含反斜杠）；Windows 请用 qm_push.ps1"
        ));
    }
    if text.starts_with('~') {
        return Err(format!("{label}不能用 ~，请写绝对路径"));
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("{label}必须是 POSIX 绝对路径（不能是盘符路径）"));
    }
    if !text.starts_with('/') {
        return Err(format!("{label}要以 / 开头的绝对路径"));
    }
    // 去重斜杠同时完成“末尾斜杠 / 双斜杠”的规范化。
    let segments: Vec<&str> = text.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return Err(format!("{label}不能是根目录"));
    }
    for seg in &segments {
        if *seg == "." || *seg == ".." {
            return Err(format!("{label}不能包含 . 或 .. 路径段"));
        }
        if seg.len() > MAX_PLAN_SEGMENT_BYTES {
            return Err(format!("{label}有一段超过 {MAX_PLAN_SEGMENT_BYTES} 字节"));
        }
    }
    let normalized = format!("/{}", segments.join("/"));
    if normalized.len() > MAX_PLAN_PATH_BYTES {
        return Err(format!("{label}超过 {MAX_PLAN_PATH_BYTES} 字节"));
    }
    Ok(normalized)
}

/// 源目录输入 → 规范化的 POSIX 绝对路径。
pub fn normalize_source_input(line: &str) -> Result<String, String> {
    normalize_abs_input(line, "源目录")
}

/// 客户端共享挂载点 → 规范化的 POSIX 绝对路径。
pub fn normalize_mount_input(line: &str) -> Result<String, String> {
    normalize_abs_input(line, "客户端共享挂载点")
}

/// 源路径 → 共享里的 `--subdir`：去掉开头 `/`，逐段校验。
///
/// `--subdir` 只能由源路径派生，不接受用户自由文本——这样“云端层级 = 源端层级”由构造
/// 保证，而不是靠用户填对。
pub fn derive_subdir(source: &str) -> Result<String, String> {
    if !source.starts_with('/') {
        return Err("源目录要以 / 开头".into());
    }
    // `is_safe_rel` 本身不拒控制字符，这里单独拦一次。
    if source.chars().any(char::is_control) {
        return Err("源目录含控制字符".into());
    }
    let subdir = source.trim_start_matches('/');
    if subdir.is_empty() {
        return Err("源目录不能是根目录".into());
    }
    if subdir
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("源目录不能包含空段、. 或 ..".into());
    }
    if subdir.split('/').next() == Some(super::TOMBSTONE_NAME) {
        return Err(format!("源目录首段不能是 {}", super::TOMBSTONE_NAME));
    }
    if !super::mirror::is_safe_rel(subdir) {
        return Err("源目录不是合法的共享内相对路径".into());
    }
    Ok(subdir.to_string())
}

/// 校验源目录列表并给出每个源对应的 `--subdir`。
///
/// 入参是 `(行号, 规范化后的绝对路径)`；行号只用于报错定位，**错误信息不回显路径**。
/// 同一份清单键 `dest::client/subdir`（见 `qm_push.py`）对应一个源，所以两个源映射到
/// 同一子目录（或互为上下级）必须拒绝——否则它们会把对方的文件判成“已删除”。
pub fn check_sources(sources: &[(usize, String)]) -> Result<Vec<String>, String> {
    if sources.len() > MAX_PLAN_SOURCES {
        return Err(format!("一次最多 {MAX_PLAN_SOURCES} 个源目录"));
    }
    let mut out: Vec<String> = Vec::with_capacity(sources.len());
    let mut seen: Vec<(usize, String)> = Vec::with_capacity(sources.len());
    let mut total: usize = 0;
    for (line, source) in sources {
        total += source.len();
        let subdir = derive_subdir(source)?;
        let lower = subdir.to_lowercase();
        for (prev_line, prev_lower) in &seen {
            if *prev_lower == lower {
                return Err(format!(
                    "第 {line} 行与第 {prev_line} 行映射到同一目录，请为每个源保留不同的层级"
                ));
            }
            if lower.starts_with(&format!("{prev_lower}/"))
                || prev_lower.starts_with(&format!("{lower}/"))
            {
                return Err(format!(
                    "第 {line} 行与第 {prev_line} 行互为上级/下级目录，只保留其中一个源"
                ));
            }
        }
        seen.push((*line, lower));
        out.push(subdir);
    }
    if total > MAX_PLAN_TOTAL_BYTES {
        return Err(format!("所有源目录合计超过 {MAX_PLAN_TOTAL_BYTES} 字节"));
    }
    Ok(out)
}

/// 盘符映射到独立的首层目录，复用 POSIX 路径的重叠和长度检查。
pub fn windows_source(raw: &str) -> Result<String, String> {
    let path = raw.trim().trim_matches('"').replace('\\', "/");
    let bytes = path.as_bytes();
    if bytes.len() < 4 || !bytes[0].is_ascii_alphabetic() || &bytes[1..3] != b":/" {
        return Err("请填写带盘符的目录，例如 D:\\Photos".into());
    }
    let tail = path[3..].trim_end_matches('/');
    if tail.is_empty() || !windows_parts(tail) {
        return Err("源目录含非法路径段或指向整个磁盘".into());
    }
    normalize_source_input(&format!("/{}/{tail}", (bytes[0] as char).to_ascii_uppercase()))
}

fn windows_parts(path: &str) -> bool {
    path.split('/').all(|p| {
        !p.is_empty() && !p.ends_with(['.', ' '])
            && !p.contains([':', '*', '?', '"', '<', '>', '|'])
            && !p.chars().any(char::is_control)
    })
}

pub fn windows_share(raw: &str) -> Result<String, String> {
    let path = raw.trim().replace('\\', "/");
    let share = path.trim_end_matches('/').strip_prefix("//").unwrap_or_default();
    if !share.contains('/') || !windows_parts(share) || share.len() > MAX_PLAN_PATH_BYTES {
        return Err("请填写 SMB 共享根，例如 \\\\nas\\inbox".into());
    }
    Ok(format!("\\\\{}", share.replace('/', "\\")))
}

/// 客户端配置以数据形式嵌入，用户输入不会作为脚本语法执行。
pub fn device_script(windows: bool, config: &serde_json::Value) -> String {
    let encoded = hex::encode(config.to_string());
    if windows {
        let script = include_str!("../../scripts/client-push/device.ps1.in")
            .replace("__CONFIG__", &encoded)
            .replace("__CLIENT__", include_str!("../../scripts/client-push/qm_push.ps1"));
        // 批处理入口必须从首字节开始，使用 Windows 换行，内嵌脚本按 UTF-8 读取。
        include_str!("../../scripts/client-push/device.cmd.in")
            .replace("__SCRIPT__", &script)
            .replace("\r\n", "\n")
            .replace('\n', "\r\n")
    } else {
        let shortcut = if config["platform"] == "macos" {
            include_str!("../../scripts/client-push/mac_shortcut.py.in")
        } else {
            ""
        };
        include_str!("../../scripts/client-push/device.py.in")
            .replace("# __MAC__", shortcut)
            .replace("__CONFIG__", &encoded)
            .replace("__CLIENT__", &hex::encode(include_bytes!("../../scripts/client-push/qm_push.py")))
    }
}

/// POSIX 单引号转义。
///
/// 用转义而不是字符白名单：单引号里的 `$`、反引号、`'` 本身都安全，白名单反而会误伤
/// 合法的路径字符。控制字符无法安全地放进一行脚本，直接拒绝。
pub fn sh_quote(text: &str) -> Result<String, String> {
    if text.chars().any(char::is_control) {
        return Err("路径含控制字符，拒绝生成脚本".into());
    }
    Ok(format!("'{}'", text.replace('\'', "'\\''")))
}

/// 渲染客户端转移脚本。
///
/// 故意**不用 `set -e`**：一台设备有多棵树时，第一棵失败不应挡住后面的树。每个源独立
/// 执行，最终退出码取最大值（2 > 1 > 0），保留 `qm_push.py` 的失败语义。
pub fn render_script(
    queue_subdir: &str,
    device: &str,
    mount: &str,
    sources: &[String],
    when: &str,
) -> Result<String, String> {
    validate_device_name(device)?;
    if !super::mirror::is_safe_rel(queue_subdir) {
        return Err("队列子目录不合法".into());
    }

    let mut out = String::new();
    out.push_str("#!/bin/sh\n");
    out.push_str(&format!(
        "# 由 quantumark 生成：队列 {queue_subdir} / 设备 {device} / {when}\n"
    ));
    out.push_str("# 退出码 0 只表示文件写进了共享队列，不代表已到 115。\n");
    out.push_str("# 先看会传什么：给任一命令加 --dry-run；小文件多时可加 --jobs 16。\n");
    out.push_str("set -u\n");
    out.push_str(&format!("DEST={}\n", sh_quote(mount)?));
    out.push_str(&format!("QUEUE={}\n", sh_quote(queue_subdir)?));
    out.push_str(&format!("CLIENT={}\n", sh_quote(device)?));
    out.push_str("QM_PUSH=\"${QM_PUSH:-./qm_push.py}\"\n");
    out.push_str("if [ ! -d \"$DEST\" ]; then echo \"投递目录不存在：$DEST\" >&2; exit 2; fi\n");
    out.push_str(
        "if [ ! -f \"$QM_PUSH\" ]; then echo \"找不到 qm_push.py（可用 QM_PUSH 指定）\" >&2; exit 2; fi\n",
    );
    out.push_str("# 一个源失败不挡住后面的源；退出码取最大值（2 > 1 > 0）。\n");
    out.push_str("# 可选：运行脚本时将设备回执配置文件路径作为第一个参数。\n");
    out.push_str("if [ $# -gt 0 ]; then set -- \"--receipt-config\" \"$1\"; fi\n");
    out.push_str("batch=$(mktemp) || exit 2\ntrap 'rm -f \"$batch\"' EXIT\n");
    out.push_str(&format!("set -- --capacity-batch \"$batch\" --capacity-count {} \"$@\"\n", sources.len()));
    out.push_str("rc=0\n");
    for source in sources {
        let subdir = derive_subdir(source)?;
        out.push_str(&format!("echo {}\n", sh_quote(&format!("==> {source}"))?));
        out.push_str(&format!(
            "python3 \"$QM_PUSH\" --src {} --dest \"$DEST\" --queue \"$QUEUE\" --client \"$CLIENT\" --subdir {} \"$@\"; s=$?; [ \"$s\" -gt \"$rc\" ] && rc=$s\n",
            sh_quote(source)?,
            sh_quote(&subdir)?
        ));
    }
    out.push_str("exit $rc\n");
    Ok(out)
}

/// 云端路径前缀：`<远端目录>/<设备>/<源绝对路径>/`，用于页面预览。
pub fn planned_prefix(remote_dir: &str, device: &str, subdir: &str) -> String {
    format!(
        "{}/{}/{}/",
        remote_dir.trim_end_matches('/'),
        device,
        subdir.trim_matches('/')
    )
}

/// 队列在共享里的子目录：`<全局投递目录>/<队列子目录>` 中的那一段。
///
/// 推导不出来时回退到源目录的 basename（与 `build_inbound_options` 的派生规则一致）。
pub fn queue_subdir_of(source: &str, global_path: &str) -> String {
    let src = source.trim_end_matches('/');
    let base = global_path.trim_end_matches('/');
    if !base.is_empty() {
        if let Some(rest) = src.strip_prefix(&format!("{base}/")) {
            let rest = rest.trim_matches('/');
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    src.rsplit('/').next().unwrap_or_default().to_string()
}

/// 源路径的各段里，哪些命中排除规则（`*.part`、`@eaDir` 这类）。
///
/// 只是提示：这些名字的真实文件本来就会被服务端排除，用户需要知道“这棵树不会完整备份”。
pub fn excluded_segments(subdir: &str, excludes: &[String]) -> Vec<String> {
    let mut builder = globset::GlobSetBuilder::new();
    for pattern in excludes {
        if let Ok(glob) = globset::Glob::new(pattern) {
            builder.add(glob);
        }
    }
    let Ok(set) = builder.build() else {
        return Vec::new();
    };
    subdir
        .split('/')
        .filter(|seg| !seg.is_empty() && set.is_match(*seg))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::InboundFailureRow;

    fn f(rel: &str, size: i64, mtime_s: i64) -> LocalFile {
        LocalFile {
            rel: rel.to_string(),
            size,
            mtime_ns: mtime_s * 1_000_000_000,
            abs: format!("/upload/{rel}"),
        }
    }

    #[test]
    fn 半成品与刚写入的文件被跳过() {
        let now = 1_000_000;
        assert!(skip_reason(&f("a/b.part", 1, now - 10_000), now).is_some());
        assert!(skip_reason(&f("a/b.TMP", 1, now - 10_000), now).is_some());
        // 0 秒前刚写完
        assert!(skip_reason(&f("a/b.txt", 1, now), now).is_some());
        assert!(skip_reason(&f("a/b.txt", 1, now - 60), now).is_some());
        assert!(skip_reason(&f("a/b.txt", 1, now - 121), now).is_none());
    }

    #[test]
    fn 未来时间戳按已落定放行() {
        let now = 1_000_000;
        // 客户端时钟偏快 1 小时：不能永久静默跳过
        assert!(skip_reason(&f("a/b.txt", 1, now + 3600), now).is_none());
    }

    #[test]
    fn 隔离在内容不变时保持_变化后自动放行() {
        let now = 1_000_000;
        let rows: HashMap<String, InboundFailureRow> = [(
            "a/b.txt".to_string(),
            InboundFailureRow {
                job_id: 1,
                rel: "a/b.txt".to_string(),
                attempts: 3,
                quarantined: true,
                last_size: 10,
                last_mtime_ns: (now - 500) * 1_000_000_000,
                last_run_id: Some(1),
                first_failed_at: 0,
                last_failed_at: 0,
                last_error: None,
            },
        )]
        .into_iter()
        .collect();

        let same = vec![f("a/b.txt", 10, now - 500)];
        let (picked, quarantined) = pick_candidates(&same, &rows, now);
        assert!(picked.is_empty());
        assert_eq!(quarantined, 1);

        // 内容变化（大小）→ 自动放行
        let changed = vec![f("a/b.txt", 11, now - 500)];
        let (picked, quarantined) = pick_candidates(&changed, &rows, now);
        assert_eq!(picked.len(), 1);
        assert_eq!(quarantined, 0);
    }

    #[test]
    fn 预算在设备间轮换且设备内最老优先() {
        let now = 1_000_000;
        let files = vec![
            f("d1/c", 100, now - 300),
            f("d2/a", 100, now - 500),
            f("d1/b", 100, now - 400),
        ];
        let cands = vec![0, 1, 2];
        let plan = plan_round(&files, &cands, 200, None);
        assert!(plan.truncated);
        // 本轮两台设备各取一个最老的文件
        assert_eq!(plan.order.len(), 2);
        let mut picked: Vec<&str> = plan.order.iter().map(|&i| files[i].rel.as_str()).collect();
        picked.sort();
        assert_eq!(picked, vec!["d1/b", "d2/a"]);
        let cursor = plan.next_cursor.expect("应给出下轮游标");

        // 成功项已清理，下一轮只剩最后一个。
        let plan2 = plan_round(&files, &[0], 200, Some(&cursor));
        assert_eq!(plan2.order.len(), 1);
        assert_eq!(files[plan2.order[0]].rel, "d1/c");
        assert!(plan2.next_cursor.is_none(), "取完应回卷");
    }

    #[test]
    fn 单个超大文件不会被预算永久挡住() {
        let now = 1_000_000;
        let files = vec![f("d/a", 10_000, now - 500), f("d/b", 10, now - 400)];
        let plan = plan_round(&files, &[0, 1], 100, None);
        assert_eq!(plan.order.len(), 1);
        assert_eq!(files[plan.order[0]].rel, "d/a", "最老的大文件要先放行");
    }

    #[test]
    fn 设备交替发送_预算仅够单文件时跨轮轮换() {
        let now = 1_000_000;
        let files = vec![
            f("z/1", 1, now - 100),
            f("a/1", 1, now - 900),
            f("z/2", 1, now - 200),
            f("a/2", 1, now - 800),
        ];
        let plan = plan_round(&files, &[0, 1, 2, 3], 0, None);
        let rels: Vec<&str> = plan.order.iter().map(|&i| files[i].rel.as_str()).collect();
        // 设备按名字排；设备内部仍是最老优先（z/2 比 z/1 更老）
        assert_eq!(rels, vec!["a/1", "z/2", "a/2", "z/1"]);
        assert_eq!(plan.devices.len(), 2);
        assert_eq!(plan.devices[0].name, "a");
        let first = plan_round(&files, &[0, 1, 2, 3], 1, None);
        let second = plan_round(&files, &[0, 2, 3], 1, first.next_cursor.as_deref());
        assert_eq!(first.order, vec![1]);
        assert_eq!(second.order, vec![2]);
    }

    #[test]
    fn 积压统计同时给出文件数与字节数() {
        let now = 1_000_000;
        let files = vec![f("d/a", 100, now - 500), f("d/b", 50, now - 400)];
        let plan = plan_round(&files, &[0, 1], 0, None);
        assert_eq!(plan.backlog_files, 2);
        assert_eq!(plan.backlog_bytes, 150);
        assert!(!plan.truncated);
    }

    #[test]
    fn 受压时放宽预算并减小批量() {
        let opts = InboundOptions {
            isolate_after: 3,
            budget_bytes: 1024,
            reserve_bytes: 10,
            pressure_batch: 4,
        };
        assert_eq!(effective_budget(&opts, false), 1024);
        assert_eq!(effective_budget(&opts, true), 0);
        assert_eq!(effective_batch(&opts, 128, false), 128);
        assert_eq!(effective_batch(&opts, 128, true), 4);
        assert!(is_pressured(10, Some(5)));
        assert!(!is_pressured(10, Some(50)));
        assert!(!is_pressured(10, None));
    }

    #[test]
    fn 设备从路径首段推导_根目录散文件为空() {
        assert_eq!(device_key("laptop/photos/a.jpg"), "laptop");
        assert_eq!(device_key("a.txt"), "");
        assert_eq!(seen_devices(&[f("a/x", 1, 0), f("b/y", 1, 0)]).len(), 2);
    }

    #[test]
    fn 游标编解码往返() {
        let c = encode_cursor(-15, "a/b:c.txt");
        assert_eq!(decode_cursor(&c), Some((-15, "a/b:c.txt".to_string())));
        assert_eq!(decode_cursor("坏游标"), None);
    }

    // ---------- 多根目录转移脚本 ----------

    #[test]
    fn 设备名只接受_push脚本允许的字符() {
        for ok in ["armbian", "PC-01", "laptop_jin", "a.b", "x"] {
            assert!(validate_device_name(ok).is_ok(), "{ok} 应该被接受");
        }
        for bad in ["", ".", "..", "a b", "中文", "a/b", "a\\b", "a:b", "a$b"] {
            assert!(validate_device_name(bad).is_err(), "{bad:?} 应该被拒绝");
        }
        assert!(validate_device_name(&"a".repeat(65)).is_err());
        // quantumark 是 QuantumArk 保留目录名
        let err = validate_device_name("quantumark").unwrap_err();
        assert!(err.contains("保留"), "{err}");
    }

    #[test]
    fn 源路径规范化并拒绝非_posix_输入() {
        // 末尾斜杠、双斜杠、空白、成对双引号都规范化掉
        assert_eq!(normalize_source_input("/user/code/").unwrap(), "/user/code");
        assert_eq!(
            normalize_source_input("  /user//code  ").unwrap(),
            "/user/code"
        );
        assert_eq!(
            normalize_source_input("\"/user/file1\"").unwrap(),
            "/user/file1"
        );
        assert_eq!(
            normalize_source_input("/user/code\r\n").unwrap(),
            "/user/code"
        );

        for bad in [
            "~/x",
            "./x",
            "../x",
            "D:\\x",
            "D:x",
            "/a\\b",
            "user/code",
            "/",
            "/a/../b",
            "/a/./b",
            "/a\tb",
            "/a\nb",
        ] {
            assert!(normalize_source_input(bad).is_err(), "{bad:?} 应该被拒绝");
        }
        assert!(normalize_source_input(&format!("/{}", "a".repeat(300))).is_err());
    }

    #[test]
    fn 子目录只能由源路径派生() {
        assert_eq!(derive_subdir("/user/code").unwrap(), "user/code");
        assert_eq!(
            derive_subdir("/user/file1/file2/file3").unwrap(),
            "user/file1/file2/file3"
        );
        for bad in [
            "/",
            "user/code",
            "/a//b",
            "/a/../b",
            "/a/./b",
            "/.qm-delete/x",
            "/a\tb",
        ] {
            assert!(derive_subdir(bad).is_err(), "{bad:?} 应该被拒绝");
        }
    }

    #[test]
    fn 源列表拒绝重复_前缀重叠与大小写冲突() {
        let ok = check_sources(&[
            (1, "/user/file1/file2/file3".into()),
            (2, "/user/code".into()),
        ])
        .unwrap();
        assert_eq!(ok, vec!["user/file1/file2/file3", "user/code"]);

        for (label, list) in [
            (
                "完全重复",
                vec![(1, "/user/code".into()), (2, "/user/code".into())],
            ),
            (
                "大小写重复",
                vec![(1, "/user/code".into()), (2, "/User/Code".into())],
            ),
            (
                "互为上下级",
                vec![(1, "/user".into()), (2, "/user/code".into())],
            ),
            (
                "反过来的上下级",
                vec![(1, "/user/code".into()), (2, "/user".into())],
            ),
        ] {
            let err = check_sources(&list).unwrap_err();
            assert!(!err.is_empty(), "{label} 应该被拒绝");
        }
    }

    #[test]
    fn 源数量与总长度有上限() {
        let many: Vec<(usize, String)> = (0..=MAX_PLAN_SOURCES)
            .map(|i| (i + 1, format!("/s{i}")))
            .collect();
        assert!(check_sources(&many).is_err());

        let big: Vec<(usize, String)> = (0..10)
            .map(|i| (i + 1, format!("/{}-{i}", "a".repeat(900))))
            .collect();
        assert!(check_sources(&big).is_err());
    }

    #[test]
    fn 单引号转义覆盖所有特殊字符() {
        assert_eq!(sh_quote("/user/code").unwrap(), "'/user/code'");
        assert_eq!(sh_quote("a b").unwrap(), "'a b'");
        assert_eq!(sh_quote("$(id)").unwrap(), "'$(id)'");
        assert_eq!(sh_quote("`id`").unwrap(), "'`id`'");
        assert_eq!(sh_quote("a;b").unwrap(), "'a;b'");
        assert_eq!(sh_quote("it's").unwrap(), "'it'\\''s'");
        // 控制字符没法安全放进一行脚本
        for bad in ["a\nb", "a\rb", "a\tb", "a\0b"] {
            assert!(sh_quote(bad).is_err(), "{bad:?} 应该被拒绝");
        }
    }

    #[test]
    fn 渲染的脚本逐源执行且不用_set_e() {
        let mount = DEFAULT_PLAN_MOUNT;
        let sources = vec![
            "/user/file1/file2/file3".to_string(),
            "/user/code".to_string(),
        ];
        let script = render_script("jin-nas", "armbian", mount, &sources, "2026-12-14").unwrap();

        assert!(!script.contains("set -e"), "不能用 set -e 挡住后面的源");
        assert!(script.contains("DEST='/mnt/quantumark-inbox'\n"));
        assert!(script.contains("QUEUE='jin-nas'"));
        assert!(script.contains("CLIENT='armbian'\n"));
        assert!(script.contains("--subdir 'user/file1/file2/file3'"));
        assert!(script.contains("--subdir 'user/code'"));
        // 每个源一行 python3，退出码取最大值
        let cmds: Vec<&str> = script
            .lines()
            .filter(|l| l.starts_with("python3 "))
            .collect();
        assert_eq!(cmds.len(), 2);
        for line in &cmds {
            assert!(line.contains("s=$?; [ \"$s\" -gt \"$rc\" ] && rc=$s"));
        }
        assert!(script.trim_end().ends_with("exit $rc"));
        assert!(script.contains("不代表已到 115"));
    }

    #[test]
    fn 渲染前再校验设备名与队列子目录() {
        let src = vec!["/user/code".to_string()];
        assert!(render_script("jin-nas", "a b", "/mnt/inbox", &src, "t").is_err());
        assert!(render_script("../x", "armbian", "/mnt/inbox", &src, "t").is_err());
        assert!(
            render_script("jin-nas", "armbian", "/mnt/inbox", &["/a/../b".into()], "t").is_err()
        );
    }

    #[test]
    fn 云端前缀与队列子目录推导() {
        assert_eq!(
            planned_prefix("/115open/backup/inbox", "armbian", "user/file1"),
            "/115open/backup/inbox/armbian/user/file1/"
        );
        assert_eq!(queue_subdir_of("/upload/jin-nas", "/upload"), "jin-nas");
        assert_eq!(queue_subdir_of("/upload/jin-nas/", "/upload/"), "jin-nas");
        // 不在全局投递目录下时回退到 basename
        assert_eq!(queue_subdir_of("/other/q1", "/upload"), "q1");
    }

    #[test]
    fn 源路径命中排除规则时给出提示() {
        let excludes = crate::model::default_excludes();
        let hits = excluded_segments("user/@eaDir/code", &excludes);
        assert_eq!(hits, vec!["@eaDir".to_string()]);
        assert!(excluded_segments("user/file1/code", &excludes).is_empty());
    }
}
