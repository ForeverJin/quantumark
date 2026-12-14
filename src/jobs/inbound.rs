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
    /// 按设备分段、段内按 (mtime, rel) 排好序的待传文件下标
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

/// 这个文件是否应该在本轮跳过（返回原因给日志用）。
pub fn skip_reason(f: &LocalFile, now_s: i64) -> Option<&'static str> {
    if PARTIAL_SUFFIXES
        .iter()
        .any(|suffix| f.rel.to_ascii_lowercase().ends_with(suffix))
    {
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

/// 按最老优先切出本轮预算内的一段，并给出下轮游标。
///
/// 排序键是 `(mtime_ns, rel)`；游标之后（含没取到的第一个）留给下一轮，全部取完则
/// 回卷到最小键，保证新到的更老文件最多晚一个周期。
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

    // 游标是「上一轮最后一个已传的键」，严格大于它继续；到队尾就回卷到队首，
    // 否则新到的更老文件会被永远排在游标后面。
    let start = match cursor.and_then(decode_cursor) {
        Some((ts, rel)) => sorted
            .iter()
            .position(|&i| (files[i].mtime_ns, files[i].rel.as_str()) > (ts, rel.as_str()))
            .unwrap_or(0),
        None => 0,
    };

    let mut picked: Vec<usize> = Vec::new();
    let mut used: u64 = 0;
    for &idx in sorted[start..].iter() {
        let size = files[idx].size.max(0) as u64;
        // 单个文件超过预算时仍然放行，否则大文件会被永远截在队列里
        if budget_bytes > 0 && used > 0 && used + size > budget_bytes {
            plan.truncated = true;
            break;
        }
        used += size;
        picked.push(idx);
    }
    // 只在本轮确实被截断时留下游标；没截断就置空，下一轮回卷到队首，
    // 让新到的更老文件能插进来。
    if plan.truncated {
        if let Some(&last) = picked.last() {
            plan.next_cursor = Some(encode_cursor(files[last].mtime_ns, &files[last].rel));
        }
    }

    // 按设备归组：同一设备的文件连续发送，减少目录反复创建；
    // 只在整轮候选内重排，不切碎批次。
    let mut by_device: HashMap<String, Vec<usize>> = HashMap::new();
    for idx in picked {
        let device = device_key(&files[idx].rel);
        by_device.entry(device).or_default().push(idx);
    }
    let mut devices: Vec<String> = by_device.keys().cloned().collect();
    devices.sort();
    for name in devices {
        let mut list = by_device.remove(&name).unwrap_or_default();
        list.sort_by(|&a, &b| {
            (files[a].mtime_ns, files[a].rel.as_str())
                .cmp(&(files[b].mtime_ns, files[b].rel.as_str()))
        });
        plan.devices.push(DevicePlan {
            name,
            files: list.len(),
            bytes: list.iter().map(|&i| files[i].size.max(0) as u64).sum(),
        });
        plan.order.extend(list);
    }

    plan
}

/// 设备名：相对路径首段；根目录下的散文件归到 `""`（调用方按未知处理）。
pub fn device_key(rel: &str) -> String {
    crate::model::device_of(rel)
        .map(str::to_string)
        .unwrap_or_default()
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
    fn 预算按最老优先截断并给出下轮游标() {
        let now = 1_000_000;
        let files = vec![
            f("d1/c", 100, now - 300),
            f("d2/a", 100, now - 500),
            f("d1/b", 100, now - 400),
        ];
        let cands = vec![0, 1, 2];
        let plan = plan_round(&files, &cands, 200, None);
        assert!(plan.truncated);
        // 本轮名额给最老的两个（最终发送顺序会按设备归组，所以断言集合）
        assert_eq!(plan.order.len(), 2);
        let mut picked: Vec<&str> = plan.order.iter().map(|&i| files[i].rel.as_str()).collect();
        picked.sort();
        assert_eq!(picked, vec!["d1/b", "d2/a"]);
        let cursor = plan.next_cursor.expect("应给出下轮游标");

        // 下一轮从游标继续，取到剩下的最后一个
        let plan2 = plan_round(&files, &cands, 200, Some(&cursor));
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
    fn 同设备文件相邻_设备之间按名字排序() {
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
        assert_eq!(rels, vec!["a/1", "a/2", "z/2", "z/1"]);
        assert_eq!(plan.devices.len(), 2);
        assert_eq!(plan.devices[0].name, "a");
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
}
