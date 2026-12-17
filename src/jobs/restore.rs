// 灾难恢复引擎：从云端（经 CD2）快速恢复配置、目录镜像、归档包与 MySQL 逻辑转储。
//
// 安全与不变量：
//   - 所有读云端均走 Destination trait（CD2 gRPC + /static 代理，严禁直连 115）。
//   - 临时凭据（CD2 凭据、MySQL 密码、age 私钥）只停留在内存，绝不写日志或落库。
//   - age 私钥仅在解密期间以 0600 写入 /tmp 随机临时文件，Drop 时立即覆写清零并删除。
//   - 遵守全局风控/限速策略：目录扫描与文件下载均留最小间隔，命中风控立即中止。

use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;

use super::RunAbort;
use super::mirror::{human, is_safe_rel};
use super::mysql::valid_db_name;
use super::pipeline::{SinkPipeline, StageSpec, find_mysql_client, program_available};
use super::{index_row, mtime_ns};
use crate::destination::{DestError, Destination, join_path};
use crate::manifest::{self, ImportRemap, Manifest};
use crate::model::{DestSecret, Policy, RestoreStats};
use crate::secrets::Sealer;
use crate::store::Store;

/// 镜像恢复最多扫描的远端目录数上限，防止异常目录树无限循环。
const MAX_RESTORE_DIRS: usize = 50_000;

/// 内存中的完整恢复计划（含一次性凭据，执行结束后即释放，绝不序列化落盘）。
#[derive(Clone)]
pub struct RestorePlan {
    pub address: String,
    pub root: String,
    pub secret: DestSecret,
    pub import_config: Option<ImportConfigPlan>,
    pub items: Vec<RestoreItem>,
    pub mysql_password: Option<String>,
    pub age_identity: Option<String>,
}

#[derive(Clone)]
pub struct ImportConfigPlan {
    pub manifest: Manifest,
    pub job_names: Option<Vec<String>>,
    pub apply_policy: bool,
    /// 换机迁移：把新导入任务的源目录 / 数据库地址改成新机器上的位置
    pub remap: Option<ImportRemap>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreItem {
    Mirror {
        label: String,
        remote_dir: String,
        #[serde(default)]
        subdir: Option<String>,
        target_dir: String,
        /// 默认 false：跳过本地已存在且大小一致的文件（支持中断后续跑）
        #[serde(default)]
        overwrite_same_size: bool,
        /// 这一项恢复的是清单里的哪个任务；恢复完成后给该任务回填文件索引
        #[serde(default)]
        job_name: Option<String>,
    },
    Archive {
        label: String,
        remote_file: String,
        target_dir: String,
        #[serde(default)]
        is_mysql_datadir: bool,
    },
    MysqlDump {
        label: String,
        remote_file: String,
        host: String,
        port: u16,
        user: String,
        database: String,
        #[serde(default = "default_true")]
        create_database: bool,
    },
}

fn default_true() -> bool {
    true
}

impl RestoreItem {
    pub fn label(&self) -> &str {
        match self {
            RestoreItem::Mirror { label, .. }
            | RestoreItem::Archive { label, .. }
            | RestoreItem::MysqlDump { label, .. } => label,
        }
    }

    pub fn needs_age_key(&self) -> bool {
        match self {
            RestoreItem::Mirror { .. } => false,
            RestoreItem::Archive { remote_file, .. }
            | RestoreItem::MysqlDump { remote_file, .. } => remote_file.ends_with(".age"),
        }
    }
}

/// 落盘到 `restores.summary` 的脱敏摘要（绝不含任何凭据）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestorePlanSummary {
    pub address: String,
    pub root: String,
    pub import_config: bool,
    pub items: Vec<RestoreItemSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestoreItemSummary {
    pub kind: String,
    pub label: String,
    pub remote: String,
    pub target: String,
    /// 加密备份（.age）：恢复时需要 age 私钥
    #[serde(default)]
    pub encrypted: bool,
}

impl RestorePlan {
    pub fn summary(&self) -> RestorePlanSummary {
        let items = self
            .items
            .iter()
            .map(|it| match it {
                RestoreItem::Mirror {
                    label,
                    remote_dir,
                    subdir,
                    target_dir,
                    ..
                } => {
                    let remote = match subdir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(sub) => join_path(remote_dir, sub),
                        None => remote_dir.clone(),
                    };
                    RestoreItemSummary {
                        kind: "mirror".to_string(),
                        label: label.clone(),
                        remote,
                        target: target_dir.clone(),
                        encrypted: false,
                    }
                }
                RestoreItem::Archive {
                    label,
                    remote_file,
                    target_dir,
                    is_mysql_datadir,
                } => RestoreItemSummary {
                    kind: if *is_mysql_datadir {
                        "mysql_archive".to_string()
                    } else {
                        "archive".to_string()
                    },
                    label: label.clone(),
                    remote: remote_file.clone(),
                    target: target_dir.clone(),
                    encrypted: remote_file.ends_with(".age"),
                },
                RestoreItem::MysqlDump {
                    label,
                    remote_file,
                    host,
                    port,
                    database,
                    ..
                } => RestoreItemSummary {
                    kind: "mysql_dump".to_string(),
                    label: label.clone(),
                    remote: remote_file.clone(),
                    target: format!("{host}:{port}/{database}"),
                    encrypted: remote_file.ends_with(".age"),
                },
            })
            .collect();
        RestorePlanSummary {
            address: self.address.clone(),
            root: self.root.clone(),
            import_config: self.import_config.is_some(),
            items,
        }
    }
}

/// 恢复运行上下文（独立于备份 RunCtx，复用相同的日志落盘与取消模式）。
#[derive(Clone)]
pub struct RestoreCtx {
    inner: Arc<RestoreCtxInner>,
}

struct RestoreCtxInner {
    restore_id: i64,
    policy: Policy,
    cancel: Arc<AtomicBool>,
    stats: Mutex<RestoreStats>,
    log: Mutex<std::fs::File>,
    store: Option<Arc<Store>>,
    /// 导入任务时记录的待确认项（恢复完成后供「核对后一键启用」复核）
    attention: Mutex<Vec<manifest::ImportAttention>>,
}

impl RestoreCtx {
    pub fn new(
        restore_id: i64,
        policy: Policy,
        cancel: Arc<AtomicBool>,
        log_file: std::fs::File,
        store: Option<Arc<Store>>,
    ) -> RestoreCtx {
        RestoreCtx {
            inner: Arc::new(RestoreCtxInner {
                restore_id,
                policy,
                cancel,
                stats: Mutex::new(RestoreStats::default()),
                log: Mutex::new(log_file),
                store,
                attention: Mutex::new(Vec::new()),
            }),
        }
    }

    pub fn set_attention(&self, attention: Vec<manifest::ImportAttention>) {
        if let Ok(mut a) = self.inner.attention.lock() {
            *a = attention;
        }
    }

    #[allow(dead_code)]
    pub fn attention_snapshot(&self) -> Vec<manifest::ImportAttention> {
        self.inner
            .attention
            .lock()
            .map(|a| a.clone())
            .unwrap_or_default()
    }

    pub fn policy(&self) -> &Policy {
        &self.inner.policy
    }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.inner.cancel.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancel.load(Ordering::Relaxed)
    }

    pub fn checkpoint(&self) -> Result<(), RunAbort> {
        if self.is_cancelled() {
            Err(RunAbort::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn log(&self, level: &str, msg: &str) {
        let line = format!(
            "{} [{}] {}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            level,
            msg
        );
        if let Ok(mut f) = self.inner.log.lock() {
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
        }
        eprint!("[restore#{}] {}", self.inner.restore_id, line);
    }

    pub fn info(&self, msg: impl AsRef<str>) {
        self.log("INFO", msg.as_ref());
    }

    pub fn warn(&self, msg: impl AsRef<str>) {
        self.log("WARN", msg.as_ref());
    }

    pub fn error(&self, msg: impl AsRef<str>) {
        self.log("ERROR", msg.as_ref());
    }

    pub fn with_stats(&self, f: impl FnOnce(&mut RestoreStats)) {
        let snap = {
            let Ok(mut s) = self.inner.stats.lock() else {
                return;
            };
            f(&mut s);
            s.clone()
        };
        if let Some(store) = &self.inner.store {
            let _ = store.update_restore_stats(self.inner.restore_id, &snap);
        }
    }

    pub fn stats_snapshot(&self) -> RestoreStats {
        self.inner
            .stats
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }
}

// ---------- 本地路径可写性检测与容器挂载快捷入口 ----------

#[derive(Clone, Debug, Serialize)]
pub struct PathWritableCheck {
    pub path: String,
    pub exists: bool,
    pub writable: bool,
    pub reason: Option<String>,
    pub existing_ancestor: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LocalShortcut {
    pub label: String,
    pub path: String,
    pub writable: bool,
}

/// 真实探测目标路径是否可写（对只读挂载 /host:ro、只读根文件系统、UID 权限不足均准确识别）。
pub fn check_dir_writable(raw_path: &str) -> PathWritableCheck {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return PathWritableCheck {
            path: trimmed.to_string(),
            exists: false,
            writable: false,
            reason: Some("目标目录必须填写容器内的绝对路径（以 / 开头）".to_string()),
            existing_ancestor: None,
        };
    }
    let target = Path::new(trimmed);
    if target.exists() {
        if !target.is_dir() {
            return PathWritableCheck {
                path: trimmed.to_string(),
                exists: true,
                writable: false,
                reason: Some("目标路径已存在且不是目录".to_string()),
                existing_ancestor: Some(trimmed.to_string()),
            };
        }
        match probe_dir_write(target) {
            Ok(()) => PathWritableCheck {
                path: trimmed.to_string(),
                exists: true,
                writable: true,
                reason: None,
                existing_ancestor: Some(trimmed.to_string()),
            },
            Err(reason) => PathWritableCheck {
                path: trimmed.to_string(),
                exists: true,
                writable: false,
                reason: Some(reason),
                existing_ancestor: Some(trimmed.to_string()),
            },
        }
    } else {
        // 目录尚未创建：向上找到最近的已存在祖先并检测其可写性
        let mut cur = target.parent();
        while let Some(p) = cur {
            if p.exists() {
                let anc = p.to_string_lossy().to_string();
                if !p.is_dir() {
                    return PathWritableCheck {
                        path: trimmed.to_string(),
                        exists: false,
                        writable: false,
                        reason: Some(format!("上级路径 {anc} 不是目录")),
                        existing_ancestor: Some(anc),
                    };
                }
                return match probe_dir_write(p) {
                    Ok(()) => PathWritableCheck {
                        path: trimmed.to_string(),
                        exists: false,
                        writable: true,
                        reason: None,
                        existing_ancestor: Some(anc),
                    },
                    Err(reason) => PathWritableCheck {
                        path: trimmed.to_string(),
                        exists: false,
                        writable: false,
                        reason: Some(format!("上级目录 {anc} 不可写：{reason}")),
                        existing_ancestor: Some(anc),
                    },
                };
            }
            cur = p.parent();
        }
        PathWritableCheck {
            path: trimmed.to_string(),
            exists: false,
            writable: false,
            reason: Some("找不到可用的上级目录".to_string()),
            existing_ancestor: None,
        }
    }
}

fn probe_dir_write(dir: &Path) -> Result<(), String> {
    let mut rnd = [0u8; 6];
    rand::fill(&mut rnd[..]);
    let probe = dir.join(format!(".qm-write-probe-{}", hex::encode(rnd)));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => {
            let msg = match e.raw_os_error() {
                Some(30) => "当前为只读挂载（请在 docker-compose.yml 挂载可写目录如 /restore:rw，或改选其它可写目录）".to_string(),
                Some(13) => "权限不足（请检查宿主机目录属主是否与容器 QM_UID/QM_GID 一致）".to_string(),
                _ => format!("{e}"),
            };
            Err(msg)
        }
    }
}

/// 探测当前容器内存在的常用挂载快捷入口（含可写状态）。
pub fn detect_local_shortcuts() -> Vec<LocalShortcut> {
    let candidates = [
        ("/restore", "恢复目录 /restore"),
        ("/upload", "投递目录 /upload"),
        ("/backuphub", "中转目录 /backuphub"),
        ("/host", "宿主机根 /host"),
        ("/mnt/source", "挂载目录 /mnt/source"),
    ];
    let mut out = Vec::new();
    for (path, label) in candidates {
        if Path::new(path).is_dir() {
            let check = check_dir_writable(path);
            out.push(LocalShortcut {
                label: label.to_string(),
                path: path.to_string(),
                writable: check.writable,
            });
        }
    }
    out
}

/// 为某个清单任务推算最合适的默认恢复目录（「看任务需要」：原路径可写就保留，只读则建议可写挂载目录）。
///
/// `avoid` 是「开启上传后删本地」的任务源目录：恢复出来的文件落进去，下一轮就会被
/// 传上云端再删掉，等于刚恢复又丢一份。这里只影响**推荐**，硬拦截在 `restore_start`。
pub fn suggest_target_dir(
    original_source: &str,
    job_name: &str,
    avoid: &[String],
) -> (String, PathWritableCheck, Option<String>) {
    let orig = original_source.trim();
    if !orig.is_empty() && orig.starts_with('/') {
        let orig_check = check_dir_writable(orig);
        if orig_check.writable && !is_inside_any(orig, avoid) {
            return (orig.to_string(), orig_check, None);
        }
    }

    let safe_name = sanitize_dir_segment(job_name);
    // /upload 常是「上传后删本地」任务的源目录（投递队列），不能作为恢复落点
    // 推荐给这类任务；先试 /restore，再试其余。
    for base in ["/restore", "/backuphub", "/upload"] {
        if is_inside_any(base, avoid) {
            continue;
        }
        if Path::new(base).is_dir() && check_dir_writable(base).writable {
            let suggested = format!("{base}/{safe_name}");
            let check = check_dir_writable(&suggested);
            let note = if orig.is_empty() {
                None
            } else {
                Some(format!(
                    "原路径 {orig} 当前不可写，已默认改为可写目录 {suggested}（也可自行修改或按需在 compose 中开放对应目录可写）"
                ))
            };
            return (suggested, check, note);
        }
    }

    const MOUNT_HINT: &str =
        "当前容器未发现可写恢复目录，请在 docker-compose.yml 挂载可写目录（如 /restore:rw）或手动指定可写路径";

    // 兜底也不能给「上传后删本地」任务的源目录：那是投递队列，恢复进去会被搬走。
    let fallback = if !orig.is_empty() && !is_inside_any(orig, avoid) {
        orig.to_string()
    } else {
        let candidate = format!("/restore/{safe_name}");
        if is_inside_any(&candidate, avoid) {
            // 连 /restore 都被占作队列源目录：不猜，交给用户指定。
            let check = PathWritableCheck {
                path: String::new(),
                exists: false,
                writable: false,
                reason: Some("没有可安全使用的默认恢复目录".to_string()),
                existing_ancestor: None,
            };
            return (
                String::new(),
                check,
                Some(format!(
                    "{MOUNT_HINT}；原路径在「上传后删本地」任务的源目录内，不能作为恢复落点"
                )),
            );
        }
        candidate
    };
    let mut note = MOUNT_HINT.to_string();
    if !orig.is_empty() && is_inside_any(orig, avoid) {
        note = format!(
            "{MOUNT_HINT}；原路径 {orig} 在「上传后删本地」任务的源目录内，恢复进去会被下一轮任务传走并删除"
        );
    }
    let check = check_dir_writable(&fallback);
    (fallback, check, Some(note))
}

/// `path` 是否等于 `roots` 中的某一项，或位于其下。
pub fn is_inside_any(path: &str, roots: &[String]) -> bool {
    let p = path.trim().trim_end_matches('/');
    if p.is_empty() {
        return false;
    }
    roots.iter().any(|root| {
        let r = root.trim().trim_end_matches('/');
        !r.is_empty() && (p == r || p.starts_with(&format!("{r}/")))
    })
}

/// 从任务配置里取出源目录（只有文件类任务有）。取不到返回 `None`。
pub fn source_of(options: &serde_json::Value) -> Option<String> {
    let source = options.get("source")?.as_str()?.trim();
    (!source.is_empty()).then(|| source.to_string())
}

pub(crate) fn sanitize_dir_segment(name: &str) -> String {
    let s: String = name
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_whitespace() => '_',
            c => c,
        })
        .collect();
    let s = s.trim_matches('.').trim_matches('_').to_string();
    if s.is_empty() {
        "restored".to_string()
    } else {
        s
    }
}

// ---------- 远端版本探查 ----------

#[derive(Clone, Debug, Serialize)]
pub struct RemoteFileVersion {
    pub name: String,
    pub path: String,
    pub size: i64,
    pub write_time: Option<i64>,
    pub encrypted: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct MysqlDbBackups {
    pub database: String,
    pub versions: Vec<RemoteFileVersion>,
}

/// 列出归档目录（单层）中的 .tar.zst / .tar.zst.age 备份版本，按文件名降序（最新在前）。
pub async fn scan_archive_versions(
    dest: &dyn Destination,
    remote_dir: &str,
) -> Result<Vec<RemoteFileVersion>, DestError> {
    let entries = match dest.list_dir(remote_dir).await {
        Ok(e) => e,
        Err(DestError::NotFound(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut versions: Vec<RemoteFileVersion> = entries
        .into_iter()
        .filter(|e| !e.is_dir && is_archive_filename(&e.name))
        .map(|e| RemoteFileVersion {
            encrypted: e.name.ends_with(".age"),
            path: join_path(remote_dir, &e.name),
            name: e.name,
            size: e.size,
            write_time: e.write_time,
        })
        .collect();
    versions.sort_by(|a, b| b.name.cmp(&a.name));
    Ok(versions)
}

/// 探测 MySQL dump 远端目录下的所有数据库及其可恢复版本（兼容 `<dir>/<db>/*.sql.zst` 及直接选单个库目录）。
pub async fn scan_mysql_dump_versions(
    dest: &dyn Destination,
    remote_dir: &str,
    list_gap_ms: u64,
    skip_reserved_top: bool,
) -> Result<Vec<MysqlDbBackups>, DestError> {
    let entries = match dest.list_dir(remote_dir).await {
        Ok(e) => e,
        Err(DestError::NotFound(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };

    let mut out = Vec::new();

    // 情况 1：目录里直接放着 .sql.zst[.age]（用户选了具体某个库的子目录）
    let mut direct: Vec<RemoteFileVersion> = entries
        .iter()
        .filter(|e| !e.is_dir && is_sql_dump_filename(&e.name))
        .map(|e| RemoteFileVersion {
            encrypted: e.name.ends_with(".age"),
            path: join_path(remote_dir, &e.name),
            name: e.name.clone(),
            size: e.size,
            write_time: e.write_time,
        })
        .collect();
    if !direct.is_empty() {
        direct.sort_by(|a, b| b.name.cmp(&a.name));
        let inferred = crate::destination::split_path(remote_dir).1;
        let db_name = if valid_db_name(&inferred) {
            inferred
        } else {
            infer_db_from_filename(&direct[0].name).unwrap_or_else(|| "restored_db".to_string())
        };
        out.push(MysqlDbBackups {
            database: db_name,
            versions: direct,
        });
    }

    // 情况 2：标准结构 <remote_dir>/<db_name>/<db_name>-YYYYMMDD-HHMMSS.sql.zst[.age]
    let mut subdirs: Vec<String> = entries
        .into_iter()
        .filter(|e| e.is_dir && valid_db_name(&e.name))
        .filter(|e| !(skip_reserved_top && e.name == crate::manifest::RESERVED_DIR_NAME))
        .map(|e| e.name)
        .collect();
    subdirs.sort();

    for db in subdirs {
        if list_gap_ms > 0 {
            tokio::time::sleep(Duration::from_millis(list_gap_ms)).await;
        }
        let db_dir = join_path(remote_dir, &db);
        let sub_entries = match dest.list_dir(&db_dir).await {
            Ok(e) => e,
            Err(DestError::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        let mut versions: Vec<RemoteFileVersion> = sub_entries
            .into_iter()
            .filter(|e| !e.is_dir && is_sql_dump_filename(&e.name))
            .map(|e| RemoteFileVersion {
                encrypted: e.name.ends_with(".age"),
                path: join_path(&db_dir, &e.name),
                name: e.name,
                size: e.size,
                write_time: e.write_time,
            })
            .collect();
        if !versions.is_empty() {
            versions.sort_by(|a, b| b.name.cmp(&a.name));
            out.push(MysqlDbBackups {
                database: db,
                versions,
            });
        }
    }

    Ok(out)
}

pub fn is_archive_filename(name: &str) -> bool {
    (name.ends_with(".tar.zst") || name.ends_with(".tar.zst.age")) && !name.ends_with(".bmpart")
}

pub fn is_sql_dump_filename(name: &str) -> bool {
    (name.ends_with(".sql.zst") || name.ends_with(".sql.zst.age")) && !name.ends_with(".bmpart")
}

/// 从 `inventory_db-20261212-040014.sql.zst` 推测库名。
pub fn infer_db_from_filename(name: &str) -> Option<String> {
    let stem = name
        .strip_suffix(".sql.zst.age")
        .or_else(|| name.strip_suffix(".sql.zst"))?;
    // 去掉尾部 `-YYYYMMDD-HHMMSS`（16 个字符）
    if stem.len() > 16 {
        let split_at = stem.len() - 16;
        if stem.as_bytes()[split_at] == b'-' {
            let candidate = &stem[..split_at];
            if valid_db_name(candidate) {
                return Some(candidate.to_string());
            }
        }
    }
    if valid_db_name(stem) {
        Some(stem.to_string())
    } else {
        None
    }
}

// ---------- MySQL 连接测试 ----------

#[derive(Clone, Debug, Serialize)]
pub struct MysqlTestReport {
    pub version: String,
    pub existing_databases: Vec<String>,
}

const SYSTEM_DBS: [&str; 4] = ["information_schema", "performance_schema", "mysql", "sys"];

pub async fn test_mysql_connection(
    host: &str,
    port: u16,
    user: &str,
    password: &str,
) -> Result<MysqlTestReport, String> {
    if host.trim().is_empty() || user.trim().is_empty() {
        return Err("数据库地址和用户名不能为空".to_string());
    }
    let client = find_mysql_client().await?;
    let ver_out = Command::new(&client)
        .args([
            "-h",
            host.trim(),
            "-P",
            &port.to_string(),
            "-u",
            user.trim(),
            "-N",
            "-e",
            "SELECT VERSION()",
        ])
        .env("MYSQL_PWD", password)
        .output()
        .await
        .map_err(|e| format!("启动 {client} 失败: {e}"))?;
    if !ver_out.status.success() {
        let err = String::from_utf8_lossy(&ver_out.stderr);
        return Err(format!(
            "连接 MySQL 失败: {}",
            err.trim().replace('\n', " ")
        ));
    }
    let version = String::from_utf8_lossy(&ver_out.stdout).trim().to_string();

    let dbs_out = Command::new(&client)
        .args([
            "-h",
            host.trim(),
            "-P",
            &port.to_string(),
            "-u",
            user.trim(),
            "-N",
            "-e",
            "SHOW DATABASES",
        ])
        .env("MYSQL_PWD", password)
        .output()
        .await
        .map_err(|e| format!("查询数据库列表失败: {e}"))?;
    let mut existing = Vec::new();
    if dbs_out.status.success() {
        for line in String::from_utf8_lossy(&dbs_out.stdout).lines() {
            let db = line.trim();
            if !db.is_empty() && !SYSTEM_DBS.contains(&db.to_lowercase().as_str()) {
                existing.push(db.to_string());
            }
        }
        existing.sort();
    }
    Ok(MysqlTestReport {
        version,
        existing_databases: existing,
    })
}

// ---------- RAII 0600 临时 age 私钥文件 ----------

/// 把内存中的 age 私钥落到 /tmp 临时 0600 文件，Drop 时覆写清零并立即删除。
pub struct TempKeyFile {
    path: PathBuf,
}

impl TempKeyFile {
    pub fn create(identity_text: &str) -> Result<TempKeyFile, String> {
        let trimmed = identity_text.trim();
        if !trimmed
            .lines()
            .any(|l| l.trim().starts_with("AGE-SECRET-KEY-1"))
        {
            return Err("age 私钥格式不正确（应包含 AGE-SECRET-KEY-1... 行）".to_string());
        }
        let mut rnd = [0u8; 12];
        rand::fill(&mut rnd[..]);
        let path = std::env::temp_dir().join(format!("qm-age-{}.key", hex::encode(rnd)));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .map_err(|e| format!("创建临时密钥文件失败: {e}"))?;
        file.write_all(trimmed.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .and_then(|_| file.sync_all())
            .map_err(|e| {
                let _ = std::fs::remove_file(&path);
                format!("写入临时密钥文件失败: {e}")
            })?;
        Ok(TempKeyFile { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempKeyFile {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::metadata(&self.path) {
            let len = meta.len() as usize;
            if len > 0 {
                let zeros = vec![0u8; len];
                let _ = std::fs::write(&self.path, &zeros);
            }
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

// ---------- 执行整份恢复计划 ----------

pub async fn run_plan(
    ctx: &RestoreCtx,
    dest: &dyn Destination,
    store: &Store,
    sealer: &Sealer,
    plan: &RestorePlan,
) -> Result<(), RunAbort> {
    let total_items = plan.items.len() as u64 + u64::from(plan.import_config.is_some());
    ctx.with_stats(|s| s.items_total = total_items);

    // 预检：如果需要 age 私钥，提前构造一次（验证格式并在整轮共用，结束自动销毁）
    let needs_age = plan.items.iter().any(RestoreItem::needs_age_key);
    let temp_key = if needs_age {
        let raw = plan
            .age_identity
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RunAbort::Error("选中了 .age 加密备份，但没有提供 age 私钥".to_string())
            })?;
        Some(TempKeyFile::create(raw).map_err(RunAbort::Error)?)
    } else {
        None
    };

    // 1. 可选：先还原 QuantumArk 配置清单（目的地 + 任务默认停用）
    let mut attention: Vec<manifest::ImportAttention> = Vec::new();
    if let Some(cfg_plan) = &plan.import_config {
        ctx.checkpoint()?;
        ctx.info("正在从云端清单还原目的地与备份任务配置...");
        let remap = cfg_plan.remap.as_ref();
        let imported = manifest::import_manifest(
            store,
            sealer,
            &cfg_plan.manifest,
            &manifest::ImportOptions {
                address: &plan.address,
                root: &plan.root,
                secret: &plan.secret,
                only_job_names: cfg_plan.job_names.as_deref(),
                apply_policy: cfg_plan.apply_policy,
                remap,
                new_mysql_password: if remap.is_some_and(|r| r.save_mysql_password) {
                    plan.mysql_password.as_deref().filter(|p| !p.is_empty())
                } else {
                    None
                },
            },
        );
        match imported {
            Ok(imp) => {
                ctx.with_stats(|s| {
                    s.jobs_imported = imp.jobs_created;
                    s.imported_job_ids = imp.job_ids.clone();
                    s.items_done += 1;
                });
                ctx.set_attention(imp.attention.clone());
                let att: Vec<crate::model::RestoreAttention> = imp
                    .attention
                    .iter()
                    .map(|a| crate::model::RestoreAttention {
                        job_id: a.job_id,
                        job_name: a.job_name.clone(),
                        source: a.source.clone(),
                        missing_mysql_password: a.missing_mysql_password,
                        remote_dir_outside_root: a.remote_dir_outside_root,
                        remote_dir: a.remote_dir.clone(),
                        mysql_host: a.mysql_host.clone(),
                        mysql_port: a.mysql_port,
                        mysql_user: a.mysql_user.clone(),
                        reasons: a.reasons.clone(),
                    })
                    .collect();
                ctx.with_stats(|s| s.attention = att);
                ctx.info(format!(
                    "配置还原完成：目的地{}，新增任务 {} 个（已全部默认停用定时调度）、跳过同名任务 {} 个{}",
                    if imp.destination_created {
                        "已新建"
                    } else {
                        "已复用现有配置"
                    },
                    imp.jobs_created,
                    imp.jobs_skipped,
                    if imp.policy_applied {
                        "，限速策略已同步"
                    } else {
                        ""
                    }
                ));
                if imp.remapped_jobs > 0 {
                    ctx.info(format!(
                        "换机迁移：{} 个任务的源目录 / 数据库地址已改为新位置（本地已有的同名任务没有改动）",
                        imp.remapped_jobs
                    ));
                }
                if imp.mysql_password_saved {
                    ctx.info("已把本次填写的数据库密码加密保存到导入的「连库导出」任务");
                }
                attention = imp.attention;
            }
            Err(e) => {
                ctx.error(format!("配置还原失败: {e}"));
                ctx.with_stats(|s| s.failed += 1);
                return Err(RunAbort::Error(format!("配置还原失败: {e}")));
            }
        }
    }

    // 2. 逐项恢复数据
    let mut item_streak = 0u32;
    for (idx, item) in plan.items.iter().enumerate() {
        ctx.checkpoint()?;
        ctx.info(format!(
            "=== [{}/{}] 开始恢复：{} ===",
            idx + 1,
            plan.items.len(),
            item.label()
        ));

        let restored = match item {
            RestoreItem::Mirror {
                label,
                remote_dir,
                subdir,
                target_dir,
                overwrite_same_size,
                ..
            } => restore_mirror(
                ctx,
                dest,
                label,
                remote_dir,
                subdir.as_deref(),
                target_dir,
                *overwrite_same_size,
                manifest::covers_reserved_subtree(&plan.root, remote_dir),
            )
            .await
            .map(Restored::Mirror),
            RestoreItem::Archive {
                label,
                remote_file,
                target_dir,
                is_mysql_datadir,
            } => restore_archive(
                ctx,
                dest,
                label,
                remote_file,
                target_dir,
                *is_mysql_datadir,
                temp_key.as_ref().map(TempKeyFile::path),
            )
            .await
            .map(|_| Restored::Other),
            RestoreItem::MysqlDump {
                label,
                remote_file,
                host,
                port,
                user,
                database,
                create_database,
            } => restore_mysql_dump(
                ctx,
                dest,
                label,
                remote_file,
                host,
                *port,
                user,
                plan.mysql_password.as_deref().unwrap_or(""),
                database,
                *create_database,
                temp_key.as_ref().map(TempKeyFile::path),
            )
            .await
            .map(|_| Restored::Other),
        };

        match restored {
            Ok(Restored::Mirror(outcome)) => {
                ctx.with_stats(|s| s.items_done += 1);
                item_streak = 0;
                if let RestoreItem::Mirror {
                    job_name,
                    remote_dir,
                    subdir,
                    target_dir,
                    ..
                } = item
                {
                    backfill_mirror_index(
                        ctx,
                        store,
                        plan,
                        job_name.as_deref(),
                        remote_dir,
                        subdir.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                        target_dir,
                        &outcome,
                    );
                }
            }
            Ok(Restored::Other) => {
                ctx.with_stats(|s| s.items_done += 1);
                item_streak = 0;
            }
            Err(RunAbort::Cancelled) => return Err(RunAbort::Cancelled),
            Err(RunAbort::RiskControl(m)) => return Err(RunAbort::RiskControl(m)),
            Err(RunAbort::TooManyFailures(n)) => return Err(RunAbort::TooManyFailures(n)),
            Err(RunAbort::Error(msg)) => {
                ctx.error(format!("{} 恢复失败：{msg}", item.label()));
                ctx.with_stats(|s| s.failed += 1);
                item_streak += 1;
                if item_streak >= ctx.policy().max_failures {
                    return Err(RunAbort::TooManyFailures(item_streak));
                }
            }
        }
    }

    // 3. 数据都落盘之后再提示哪些导入的任务不能直接启用（现在查，才不会把
    //    刚恢复出来的目录误报成「不存在」）
    for it in &attention {
        if let Some(source) = &it.source {
            if !Path::new(source).is_dir() {
                ctx.warn(format!(
                    "任务「{}」的源目录 {} 在本机不存在，启用前请改成新机器上的实际路径",
                    it.job_name, source
                ));
            }
        }
        if it.missing_mysql_password {
            ctx.warn(format!(
                "任务「{}」是连库导出，启用前请填写数据库密码",
                it.job_name
            ));
        }
    }

    Ok(())
}

enum Restored {
    Mirror(MirrorOutcome),
    Other,
}

/// 把刚恢复好的目录镜像回填到对应备份任务的 `files` 索引：任务启用后第一次运行
/// 直接进入增量比对，不必再读一遍云端目录做首次认领。
///
/// 只有恢复项确实对应本地某个镜像任务、且该任务的源目录和远端目录与本次恢复完全
/// 一致时才回填，这样 `files` 表「云端有什么」的语义不会被破坏。
#[allow(clippy::too_many_arguments)]
fn backfill_mirror_index(
    ctx: &RestoreCtx,
    store: &Store,
    plan: &RestorePlan,
    job_name: Option<&str>,
    remote_dir: &str,
    subdir: Option<&str>,
    target_dir: &str,
    outcome: &MirrorOutcome,
) {
    let Some(job_name) = job_name else {
        return;
    };
    let skip = |why: String| ctx.info(format!("不回填任务「{job_name}」的索引：{why}"));
    let job = match store.job_by_name(job_name) {
        Ok(Some(job)) => job,
        Ok(None) => {
            skip("本地没有这个任务（没有导入这份配置）".to_string());
            return;
        }
        Err(e) => {
            ctx.warn(format!("读取任务「{job_name}」失败，不回填索引: {e}"));
            return;
        }
    };
    let options: Value = serde_json::from_str(&job.options_json).unwrap_or(Value::Null);
    let norm = |p: &str| p.trim().trim_end_matches('/').to_string();

    let mode = options
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let is_mirror = match job.kind.as_str() {
        "mirror" => true,
        "mysql" => mode == "mirror",
        _ => false,
    };
    let same_dest = store
        .get_destination(job.destination_id)
        .ok()
        .flatten()
        .and_then(|d| d.config().ok())
        .map(|c| {
            crate::cd2::client::normalize_address(&c.address)
                == crate::cd2::client::normalize_address(&plan.address)
                && norm(&c.root) == norm(&plan.root)
        })
        .unwrap_or(false);
    let source = options.get("source").and_then(Value::as_str).unwrap_or("");

    if !is_mirror {
        skip("这个任务不是目录镜像".to_string());
        return;
    }
    if !same_dest {
        skip("这个任务连的不是本次恢复的云盘".to_string());
        return;
    }
    if norm(source) != norm(target_dir) {
        skip(format!(
            "任务源目录 {source} 与恢复目标目录 {target_dir} 不一致"
        ));
        return;
    }
    if norm(&job.remote_dir) != norm(remote_dir) {
        skip(format!(
            "任务远端目录 {} 与恢复的云端目录 {remote_dir} 不一致",
            job.remote_dir
        ));
        return;
    }

    // 只恢复了一个子目录、而任务索引还是空的：保持为空，让首次运行整体按大小认领；
    // 否则其余没恢复的文件会被当成新文件重新上传一遍。
    let subdir = subdir.unwrap_or("");
    let existing = store.load_files(job.id).map(|rows| rows.len()).unwrap_or(0);
    if !subdir.is_empty() && existing == 0 {
        ctx.info(format!(
            "任务「{job_name}」只恢复了子目录 {subdir}，索引保持为空，首次运行时整体认领"
        ));
        return;
    }

    let prefix = if subdir.is_empty() {
        String::new()
    } else {
        format!("{subdir}/")
    };
    let mut written = 0u64;
    let mut failed = false;
    for f in &outcome.files {
        let row = index_row(
            job.id,
            &format!("{prefix}{}", f.rel),
            f.size,
            f.mtime_ns,
            &f.remote_path,
        );
        match store.upsert_file(&row) {
            Ok(()) => written += 1,
            Err(e) => {
                failed = true;
                ctx.warn(format!("回填任务「{job_name}」的索引失败: {e}"));
                break;
            }
        }
    }
    if !failed {
        for dir in &outcome.listed_dirs {
            if let Err(e) = store.add_dir(job.id, dir) {
                ctx.warn(format!("记录任务「{job_name}」的远端目录失败: {e}"));
                break;
            }
        }
    }
    if written > 0 {
        ctx.with_stats(|s| s.files_indexed += written);
        ctx.info(format!(
            "已把 {written} 个文件回填到任务「{job_name}」的索引（按大小认领，与首次认领一致）：\
             启用后第一次运行不再读云端目录"
        ));
        if options
            .get("delete_local")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            ctx.warn(format!(
                "任务「{job_name}」开启了「上传后删除本地」：启用运行后，\
                 这些已确认在云端的文件会按该设置从本地清掉"
            ));
        }
    }
}

// ---------- 1. 目录镜像恢复 ----------

struct RemoteFileTask {
    rel: String,
    remote_path: String,
    size: i64,
    write_time: Option<i64>,
}

/// 一次目录镜像恢复的结果：已落盘（或本地已有同大小）的文件，用来回填备份任务的索引。
struct MirrorOutcome {
    files: Vec<RestoredFile>,
    /// 本次实际列过的云端目录（都已确认存在）
    listed_dirs: Vec<String>,
}

struct RestoredFile {
    /// 相对恢复根目录的路径
    rel: String,
    remote_path: String,
    size: i64,
    /// 本地文件当前的修改时间（算法与 `scan_local` 一致，比对时才认得出来）
    mtime_ns: i64,
}

#[allow(clippy::too_many_arguments)]
async fn restore_mirror(
    ctx: &RestoreCtx,
    dest: &dyn Destination,
    label: &str,
    remote_dir: &str,
    subdir: Option<&str>,
    target_dir: &str,
    overwrite_same_size: bool,
    skip_reserved_top: bool,
) -> Result<MirrorOutcome, RunAbort> {
    let check = check_dir_writable(target_dir);
    if !check.writable {
        return Err(RunAbort::Error(format!(
            "本地目标目录 {} 不可写：{}",
            target_dir,
            check.reason.unwrap_or_else(|| "未知原因".to_string())
        )));
    }
    let target_root = PathBuf::from(target_dir.trim());
    std::fs::create_dir_all(&target_root)
        .map_err(|e| RunAbort::Error(format!("创建目标目录 {} 失败: {e}", target_dir)))?;

    let remote_root = match subdir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sub) => {
            if !is_safe_rel(sub) {
                return Err(RunAbort::Error(format!("子目录路径不合法: {sub}")));
            }
            join_path(remote_dir, sub)
        }
        None => remote_dir.trim_end_matches('/').to_string(),
    };

    // 确认远端根目录存在
    match dest.stat(&remote_root).await {
        Ok(Some(e)) if e.is_dir => {}
        Ok(Some(_)) => {
            return Err(RunAbort::Error(format!("远端路径不是目录: {remote_root}")));
        }
        Ok(None) => {
            return Err(RunAbort::Error(format!("云端目录不存在: {remote_root}")));
        }
        Err(DestError::RiskControl(m)) => return Err(RunAbort::RiskControl(m)),
        Err(e) => return Err(RunAbort::Error(format!("查询云端目录失败: {e}"))),
    }

    // 广度优先扫描远端目录树（遵守 list_gap_ms 限速）
    ctx.info(format!(
        "{label}: 开始扫描云端目录 {remote_root} → {}",
        target_root.display()
    ));
    let policy = ctx.policy().clone();
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut files: Vec<RemoteFileTask> = Vec::new();
    let mut scanned_dirs: usize = 0;
    let mut listed_dirs: Vec<String> = Vec::new();
    let mut restored_files: Vec<RestoredFile> = Vec::new();

    queue.push_back((remote_root.clone(), String::new()));
    visited.insert(remote_root.clone());

    while let Some((cur_remote, cur_rel)) = queue.pop_front() {
        ctx.checkpoint()?;
        if scanned_dirs >= MAX_RESTORE_DIRS {
            ctx.warn(format!(
                "{label}: 已达单次恢复扫描目录上限（{MAX_RESTORE_DIRS}），停止继续深入"
            ));
            break;
        }
        if scanned_dirs > 0 && policy.list_gap_ms > 0 {
            tokio::time::sleep(Duration::from_millis(policy.list_gap_ms)).await;
        }
        let entries = match dest.list_dir(&cur_remote).await {
            Ok(e) => e,
            Err(DestError::RiskControl(m)) => return Err(RunAbort::RiskControl(m)),
            Err(e) => {
                return Err(RunAbort::Error(format!(
                    "列出云端目录 {cur_remote} 失败: {e}"
                )));
            }
        };
        scanned_dirs += 1;
        listed_dirs.push(cur_remote.clone());
        if scanned_dirs % 20 == 0 {
            ctx.info(format!(
                "{label}: 已扫描 {scanned_dirs} 个云端目录，发现 {} 个文件...",
                files.len()
            ));
        }

        for entry in entries {
            let name = entry.name.trim();
            if name.is_empty()
                || name == "."
                || name == ".."
                || name.contains('/')
                || name.contains('\\')
            {
                ctx.warn(format!("{label}: 跳过异常云端名称 {:?}", entry.name));
                continue;
            }
            if !entry.is_dir && (name.ends_with(".bmpart") || name.ends_with(".qmpart")) {
                continue;
            }
            let rel = if cur_rel.is_empty() {
                name.to_string()
            } else {
                format!("{cur_rel}/{name}")
            };
            if !is_safe_rel(&rel) {
                ctx.warn(format!("{label}: 跳过不安全相对路径 {rel}"));
                continue;
            }
            let remote_path = join_path(&cur_remote, name);
            if entry.is_dir {
                if cur_rel.is_empty()
                    && skip_reserved_top
                    && name == crate::manifest::RESERVED_DIR_NAME
                {
                    ctx.info(format!(
                        "{label}: 已跳过 QuantumArk 保留目录 {remote_path}（不参与恢复扫描）"
                    ));
                    continue;
                }
                if visited.insert(remote_path.clone()) {
                    queue.push_back((remote_path, rel));
                }
            } else {
                files.push(RemoteFileTask {
                    rel,
                    remote_path,
                    size: entry.size,
                    write_time: entry.write_time,
                });
            }
        }
    }

    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    let total_bytes: u64 = files.iter().map(|f| f.size.max(0) as u64).sum();
    ctx.info(format!(
        "{label}: 扫描完成，共 {scanned_dirs} 个目录、{} 个文件（约 {}）",
        files.len(),
        human(total_bytes)
    ));

    if files.is_empty() {
        ctx.info(format!("{label}: 云端目录为空，无需下载"));
        return Ok(MirrorOutcome {
            files: Vec::new(),
            listed_dirs,
        });
    }

    // 逐文件流式下载，原子落盘，支持跳过已存在同大小文件
    let mut streak = 0u32;
    let mut local_restored = 0u64;
    let mut local_skipped = 0u64;

    for (i, f) in files.iter().enumerate() {
        ctx.checkpoint()?;
        let dst = target_root.join(&f.rel);

        if !overwrite_same_size && f.size >= 0 {
            if let Ok(meta) = std::fs::metadata(&dst) {
                if meta.is_file() && meta.len() == f.size as u64 {
                    // 上次被硬中断时留下的半截临时文件顺手清掉
                    let _ = std::fs::remove_file(temp_part_path(&dst));
                    // 符号链接备份任务不扫描，也就不能进索引
                    if let Ok(lm) = std::fs::symlink_metadata(&dst) {
                        if lm.is_file() {
                            restored_files.push(RestoredFile {
                                rel: f.rel.clone(),
                                remote_path: f.remote_path.clone(),
                                size: f.size,
                                mtime_ns: mtime_ns(&lm),
                            });
                        }
                    }
                    local_skipped += 1;
                    ctx.with_stats(|s| s.skipped += 1);
                    continue;
                }
            }
        }

        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                RunAbort::Error(format!("创建本地目录 {} 失败: {e}", parent.display()))
            })?;
        }

        let part = temp_part_path(&dst);
        let file = match tokio::fs::File::create(&part).await {
            Ok(fh) => fh,
            Err(e) => {
                ctx.error(format!(
                    "{label}: 创建临时文件 {} 失败: {e}",
                    part.display()
                ));
                ctx.with_stats(|s| s.failed += 1);
                streak += 1;
                if streak >= policy.max_failures {
                    return Err(RunAbort::TooManyFailures(streak));
                }
                continue;
            }
        };

        let progress = Arc::new(AtomicU64::new(0));
        let ticker = if f.size >= 10 * 1024 * 1024 {
            Some(spawn_restore_progress(
                ctx,
                progress.clone(),
                format!("{label}/{}", f.rel),
            ))
        } else {
            None
        };

        let dl = dest
            .download(&f.remote_path, Box::new(file), progress, ctx.cancel_flag())
            .await;
        if let Some(t) = ticker {
            t.abort();
        }

        match dl {
            Ok(written) => {
                if f.size >= 0 && written != f.size as u64 {
                    let _ = std::fs::remove_file(&part);
                    ctx.error(format!(
                        "{label}: {} 大小不匹配（远端 {} 字节，实收 {written} 字节）",
                        f.rel, f.size
                    ));
                    ctx.with_stats(|s| s.failed += 1);
                    streak += 1;
                    if streak >= policy.max_failures {
                        return Err(RunAbort::TooManyFailures(streak));
                    }
                    continue;
                }
                // 修改时间设成云端记录的时间，也就是这个版本上传到 115 的时间。CD2 的上传接口
                // 不带源文件时间，原始修改时间云端没有保存，这里没法还原成原值。
                if let Some(ts) = f.write_time.filter(|t| *t > 0) {
                    if let Ok(fh) = std::fs::OpenOptions::new().write(true).open(&part) {
                        let mtime = UNIX_EPOCH + Duration::from_secs(ts as u64);
                        let _ = fh.set_modified(mtime);
                    }
                }
                if let Err(e) = std::fs::rename(&part, &dst) {
                    let _ = std::fs::remove_file(&part);
                    return Err(RunAbort::Error(format!(
                        "原子写入 {} 失败: {e}",
                        dst.display()
                    )));
                }
                // 回填索引用的是落盘后的真实修改时间：任务比对的是本地文件的 mtime，
                // 索引里必须记同一个值，否则启用后会把这些文件全部当成「已修改」重传。
                if f.size >= 0 {
                    if let Ok(lm) = std::fs::symlink_metadata(&dst) {
                        if lm.is_file() {
                            restored_files.push(RestoredFile {
                                rel: f.rel.clone(),
                                remote_path: f.remote_path.clone(),
                                size: f.size,
                                mtime_ns: mtime_ns(&lm),
                            });
                        }
                    }
                }
                local_restored += 1;
                streak = 0;
                ctx.with_stats(|s| {
                    s.files_restored += 1;
                    s.bytes_restored += written;
                });
                if local_restored <= 5 || local_restored % 50 == 0 || i + 1 == files.len() {
                    ctx.info(format!(
                        "{label}: 已恢复 {local_restored} 个文件（跳过 {local_skipped}，进度 {}/{}，当前 {} {}）",
                        i + 1,
                        files.len(),
                        f.rel,
                        human(written)
                    ));
                }
            }
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                if ctx.is_cancelled() {
                    return Err(RunAbort::Cancelled);
                }
                if e.abort_run() {
                    return Err(RunAbort::RiskControl(e.message().to_string()));
                }
                ctx.error(format!("{label}: 下载 {} 失败: {e}", f.rel));
                ctx.with_stats(|s| s.failed += 1);
                streak += 1;
                if streak >= policy.max_failures {
                    return Err(RunAbort::TooManyFailures(streak));
                }
            }
        }

        if policy.file_gap_ms > 0 && i + 1 < files.len() {
            tokio::time::sleep(Duration::from_millis(policy.file_gap_ms)).await;
        }
    }

    ctx.info(format!(
        "{label}: 目录镜像恢复结束（下载 {local_restored} 个，跳过已有 {local_skipped} 个）"
    ));
    Ok(MirrorOutcome {
        files: restored_files,
        listed_dirs,
    })
}

fn temp_part_path(dst: &Path) -> PathBuf {
    let mut name = dst
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".qmpart");
    dst.with_file_name(name)
}

// ---------- 2. 目录 / MySQL 数据目录归档流式恢复 ----------

async fn restore_archive(
    ctx: &RestoreCtx,
    dest: &dyn Destination,
    label: &str,
    remote_file: &str,
    target_dir: &str,
    is_mysql_datadir: bool,
    age_key_path: Option<&Path>,
) -> Result<(), RunAbort> {
    let check = check_dir_writable(target_dir);
    if !check.writable {
        return Err(RunAbort::Error(format!(
            "本地目标目录 {} 不可写：{}",
            target_dir,
            check.reason.unwrap_or_else(|| "未知原因".to_string())
        )));
    }
    let target = PathBuf::from(target_dir.trim());
    std::fs::create_dir_all(&target)
        .map_err(|e| RunAbort::Error(format!("创建目标目录 {} 失败: {e}", target_dir)))?;

    if is_mysql_datadir {
        if let Ok(mut rd) = std::fs::read_dir(&target) {
            if rd.next().is_some() {
                ctx.warn(format!(
                    "{label}: 目标目录 {} 非空；MySQL 数据目录通常应先停库并恢复到空目录",
                    target.display()
                ));
            }
        }
    }

    let encrypted = remote_file.ends_with(".age");
    if encrypted && age_key_path.is_none() {
        return Err(RunAbort::Error(format!(
            "{label}: 归档已加密（.age），需要提供 age 私钥"
        )));
    }
    if !program_available("tar").await {
        return Err(RunAbort::Error("容器里找不到 tar".to_string()));
    }
    if !program_available("zstd").await {
        return Err(RunAbort::Error("容器里找不到 zstd".to_string()));
    }
    if encrypted && !program_available("age").await {
        return Err(RunAbort::Error(
            "归档已加密，但容器里找不到 age".to_string(),
        ));
    }

    let mut stages = Vec::new();
    if let Some(key) = age_key_path.filter(|_| encrypted) {
        stages.push(StageSpec::new(
            "age",
            vec!["-d".into(), "-i".into(), key.display().to_string()],
        ));
    }
    stages.push(StageSpec::new("zstd", vec!["-d".into(), "-q".into()]));
    stages.push(StageSpec::new(
        "tar",
        vec![
            "--no-same-owner".into(),
            "-xf".into(),
            "-".into(),
            "-C".into(),
            target.display().to_string(),
        ],
    ));

    ctx.info(format!(
        "{label}: 开始流式解压 {remote_file} → {}（{}）",
        target.display(),
        if encrypted {
            "age 解密 + zstd 解压 + tar"
        } else {
            "zstd 解压 + tar"
        }
    ));

    let bytes = stream_download_into_pipeline(ctx, dest, label, remote_file, stages).await?;
    ctx.with_stats(|s| {
        s.files_restored += 1;
        s.bytes_restored += bytes;
    });
    ctx.info(format!(
        "{label}: 归档解压完成（已读取 {}，目录 {}）",
        human(bytes),
        target.display()
    ));
    Ok(())
}

// ---------- 3. MySQL 逻辑转储流式恢复 ----------

#[allow(clippy::too_many_arguments)]
async fn restore_mysql_dump(
    ctx: &RestoreCtx,
    dest: &dyn Destination,
    label: &str,
    remote_file: &str,
    host: &str,
    port: u16,
    user: &str,
    password: &str,
    database: &str,
    create_database: bool,
    age_key_path: Option<&Path>,
) -> Result<(), RunAbort> {
    let host = host.trim();
    let user = user.trim();
    let database = database.trim();
    if host.is_empty() || user.is_empty() {
        return Err(RunAbort::Error(
            "目标 MySQL 地址和用户名不能为空".to_string(),
        ));
    }
    if !valid_db_name(database) {
        return Err(RunAbort::Error(format!("目标数据库名不合法: {database}")));
    }

    let encrypted = remote_file.ends_with(".age");
    if encrypted && age_key_path.is_none() {
        return Err(RunAbort::Error(format!(
            "{label}: 转储文件已加密（.age），需要提供 age 私钥"
        )));
    }
    let client = find_mysql_client().await.map_err(RunAbort::Error)?;
    if !program_available("zstd").await {
        return Err(RunAbort::Error("容器里找不到 zstd".to_string()));
    }
    if encrypted && !program_available("age").await {
        return Err(RunAbort::Error(
            "转储已加密，但容器里找不到 age".to_string(),
        ));
    }

    // 导入前确保目标库存在（库名已经过 valid_db_name 严格校验）
    if create_database {
        let sql = format!(
            "CREATE DATABASE IF NOT EXISTS `{database}` DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"
        );
        let out = Command::new(&client)
            .args(["-h", host, "-P", &port.to_string(), "-u", user, "-e", &sql])
            .env("MYSQL_PWD", password)
            .output()
            .await
            .map_err(|e| RunAbort::Error(format!("连接目标 MySQL 失败: {e}")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(RunAbort::Error(format!(
                "创建目标库 {database} 失败: {}",
                err.trim().replace('\n', " ")
            )));
        }
        ctx.info(format!("{label}: 目标库 `{database}` 已就绪"));
    }

    let mut stages = Vec::new();
    if let Some(key) = age_key_path.filter(|_| encrypted) {
        stages.push(StageSpec::new(
            "age",
            vec!["-d".into(), "-i".into(), key.display().to_string()],
        ));
    }
    stages.push(StageSpec::new("zstd", vec!["-d".into(), "-q".into()]));
    stages.push(
        StageSpec::new(
            &client,
            vec![
                "-h".into(),
                host.to_string(),
                "-P".into(),
                port.to_string(),
                "-u".into(),
                user.to_string(),
                "--default-character-set=utf8mb4".into(),
                database.to_string(),
            ],
        )
        .with_env("MYSQL_PWD", password.to_string()),
    );

    ctx.info(format!(
        "{label}: 开始流式导入 {remote_file} → {host}:{port}/{database}（{}）",
        if encrypted {
            "age 解密 + zstd 解压 + mariadb 导入"
        } else {
            "zstd 解压 + mariadb 导入"
        }
    ));

    let bytes = stream_download_into_pipeline(ctx, dest, label, remote_file, stages).await?;
    ctx.with_stats(|s| {
        s.files_restored += 1;
        s.bytes_restored += bytes;
    });
    ctx.info(format!(
        "{label}: 数据库 `{database}` 导入完成（已读取 {}）",
        human(bytes)
    ));
    Ok(())
}

/// 共用核心：把云端文件流式灌入 SinkPipeline，并在失败时优先透传子进程真实 stderr。
async fn stream_download_into_pipeline(
    ctx: &RestoreCtx,
    dest: &dyn Destination,
    label: &str,
    remote_file: &str,
    stages: Vec<StageSpec>,
) -> Result<u64, RunAbort> {
    let mut pipe = SinkPipeline::start(stages).map_err(RunAbort::Error)?;
    let writer = pipe.take_writer();
    let progress = Arc::new(AtomicU64::new(0));
    let ticker = spawn_restore_progress(ctx, progress.clone(), label.to_string());

    let dl = dest
        .download(remote_file, writer, progress, ctx.cancel_flag())
        .await;
    ticker.abort();

    match dl {
        Ok(bytes) => match pipe.finish().await {
            Ok(()) => Ok(bytes),
            Err(e) => Err(RunAbort::Error(format!("解压/导入进程失败：{e}"))),
        },
        Err(e) => {
            if ctx.is_cancelled() {
                pipe.kill();
                return Err(RunAbort::Cancelled);
            }
            if e.abort_run() {
                pipe.kill();
                return Err(RunAbort::RiskControl(e.message().to_string()));
            }
            // 如果是写入管道中断（BrokenPipe），优先等待子进程退出拿到真正原因（如私钥错误/SQL报错）
            if matches!(e, DestError::Other(_)) {
                if let Ok(Err(pipe_err)) =
                    tokio::time::timeout(Duration::from_secs(5), pipe.finish()).await
                {
                    return Err(RunAbort::Error(format!("解压/导入进程失败：{pipe_err}")));
                }
            } else {
                pipe.kill();
            }
            Err(RunAbort::Error(format!("下载失败：{e}")))
        }
    }
}

fn spawn_restore_progress(
    ctx: &RestoreCtx,
    progress: Arc<AtomicU64>,
    label: String,
) -> tokio::task::JoinHandle<()> {
    let ctx = ctx.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(15)).await;
            if ctx.is_cancelled() {
                return;
            }
            let got = progress.load(Ordering::Relaxed);
            if got > 0 {
                ctx.info(format!("{label}: 已下载 {}", human(got)));
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::fake::{FakeDest, fast_policy};
    use crate::jobs::pipeline::{Pipeline, StageSpec};
    use crate::manifest::{ManifestDest, ManifestJob};
    use crate::store::now;

    fn test_restore_ctx(policy: Policy) -> (RestoreCtx, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join("restore.log")).unwrap();
        let ctx = RestoreCtx::new(1, policy, Arc::new(AtomicBool::new(false)), file, None);
        (ctx, dir)
    }

    #[test]
    fn 临时私钥文件离开作用域即删除() {
        let key_path;
        {
            let f = TempKeyFile::create(
                "# created: test\nAGE-SECRET-KEY-1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ\n",
            )
            .unwrap();
            key_path = f.path().to_path_buf();
            assert!(key_path.exists());
        }
        assert!(!key_path.exists());
        assert!(TempKeyFile::create("invalid-key").is_err());
    }

    #[test]
    fn 推测库名与文件名过滤() {
        assert_eq!(
            infer_db_from_filename("inventory_db-20261212-040014.sql.zst").as_deref(),
            Some("inventory_db")
        );
        assert_eq!(
            infer_db_from_filename("my-app-20261212-040014.sql.zst.age").as_deref(),
            Some("my-app")
        );
        assert!(is_archive_filename("20261212-030000.tar.zst"));
        assert!(is_archive_filename("20261212-030000.tar.zst.age"));
        assert!(!is_archive_filename("20261212-030000.tar.zst.bmpart"));
    }

    #[test]
    fn 可写性检测覆盖正常目录与新子目录与非法路径() {
        let dir = tempfile::tempdir().unwrap();
        let ok = check_dir_writable(&dir.path().to_string_lossy());
        assert!(ok.writable);
        assert!(ok.exists);

        // 尚未创建的嵌套子目录：向上查到临时目录可写
        let sub = dir.path().join("nested/sub");
        let sub_check = check_dir_writable(&sub.to_string_lossy());
        assert!(sub_check.writable);
        assert!(!sub_check.exists);

        // 相对路径直接判不可写
        assert!(!check_dir_writable("relative/path").writable);

        // 目标是普通文件时判不可写
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"hi").unwrap();
        assert!(!check_dir_writable(&file.to_string_lossy()).writable);
    }

    #[test]
    fn 路径相交判断覆盖同路径_子目录_前缀相似() {
        let roots = vec!["/upload".to_string(), "/srv/inbox/".to_string()];
        assert!(is_inside_any("/upload", &roots));
        assert!(is_inside_any("/upload/", &roots));
        assert!(is_inside_any("/upload/a/b", &roots));
        assert!(is_inside_any("/srv/inbox/x", &roots));
        assert!(!is_inside_any("/upload2", &roots));
        assert!(!is_inside_any("/upload2/a", &roots));
        assert!(!is_inside_any("/restore", &roots));
        assert!(!is_inside_any("", &roots));
    }

    #[test]
    fn 恢复目录推荐避开上传后删本地的源目录() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let queue = format!("{root}/upload");
        std::fs::create_dir_all(&queue).unwrap();
        let avoid = vec![queue.clone()];

        // 原路径在队列内：不能直接沿用，即便可写
        let inside = format!("{queue}/photos");
        let (target, _check, note) = suggest_target_dir(&inside, "任务", &avoid);
        assert!(!is_inside_any(&target, &avoid), "推荐路径落进了队列: {target}");
        assert!(
            note.unwrap_or_default().contains("上传后删本地"),
            "note 应解释原因"
        );

        // 原路径不在队列内且可写：直接沿用，不给提示
        let outside = format!("{root}/photos");
        std::fs::create_dir_all(&outside).unwrap();
        let (target, _, note) = suggest_target_dir(&outside, "任务", &avoid);
        assert_eq!(target, outside);
        assert!(note.is_none());
    }

    #[tokio::test]
    async fn 镜像恢复跳过根下保留目录且不下载() {
        let fake = FakeDest::new();
        fake.put("/115open/backup/a.txt", b"hello");
        fake.put("/115open/backup/quantumark/config/quantumark-manifest.json", b"{}");
        fake.put("/115open/backup/quantumark/other/x.bin", b"xx");
        let dst = tempfile::tempdir().unwrap();
        let (ctx, _log) = test_restore_ctx(fast_policy());
        let out = restore_mirror(
            &ctx,
            &fake,
            "镜像",
            "/115open/backup",
            None,
            &dst.path().to_string_lossy(),
            false,
            true,
        )
        .await
        .unwrap();
        assert!(dst.path().join("a.txt").exists());
        assert!(!dst.path().join("quantumark").exists(), "保留目录不应被下载");
        assert_eq!(out.files.len(), 1);
        assert_eq!(out.files[0].rel, "a.txt");
        assert!(!fake.downloads.lock().unwrap().iter().any(|p| p.contains("quantumark")));
    }

    #[tokio::test]
    async fn mysql转储扫描跳过根下保留目录() {
        let fake = FakeDest::new();
        fake.put("/115open/backup/app/app-20261212-040000.sql.zst", b"sql");
        fake.put("/115open/backup/quantumark/config/x.sql.zst", b"nope");
        let dbs = scan_mysql_dump_versions(&fake, "/115open/backup", 0, true)
            .await
            .unwrap();
        assert_eq!(dbs.len(), 1);
        assert_eq!(dbs[0].database, "app");
        assert!(!dbs.iter().any(|d| d.database == "quantumark"));
    }

    #[tokio::test]
    async fn 镜像恢复支持递归断点跳过与子目录过滤() {
        let fake = FakeDest::new();
        fake.put("/115open/backup/a.txt", b"hello");
        fake.put("/115open/backup/sub/b.bin", b"0123456789");
        fake.put("/115open/backup/sub/half.bmpart", b"ignored");

        let dst = tempfile::tempdir().unwrap();
        let (ctx, _log) = test_restore_ctx(fast_policy());

        restore_mirror(
            &ctx,
            &fake,
            "镜像",
            "/115open/backup",
            None,
            &dst.path().to_string_lossy(),
            false,
            false,
        )
        .await
        .unwrap();

        assert_eq!(std::fs::read(dst.path().join("a.txt")).unwrap(), b"hello");
        assert_eq!(
            std::fs::read(dst.path().join("sub/b.bin")).unwrap(),
            b"0123456789"
        );
        assert!(!dst.path().join("sub/half.bmpart").exists());
        assert_eq!(fake.downloads.lock().unwrap().len(), 2);

        // 二次恢复默认跳过已存在同大小文件（不发任何下载）
        let (ctx2, _log2) = test_restore_ctx(fast_policy());
        restore_mirror(
            &ctx2,
            &fake,
            "镜像",
            "/115open/backup",
            None,
            &dst.path().to_string_lossy(),
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(ctx2.stats_snapshot().skipped, 2);
        assert_eq!(fake.downloads.lock().unwrap().len(), 2);

        // 子目录过滤只恢复 sub 下的文件
        let dst_sub = tempfile::tempdir().unwrap();
        let (ctx3, _log3) = test_restore_ctx(fast_policy());
        restore_mirror(
            &ctx3,
            &fake,
            "子目录",
            "/115open/backup",
            Some("sub"),
            &dst_sub.path().to_string_lossy(),
            false,
            false,
        )
        .await
        .unwrap();
        assert!(dst_sub.path().join("b.bin").exists());
        assert!(!dst_sub.path().join("a.txt").exists());
    }

    #[tokio::test]
    async fn 镜像恢复遇风控立即中止并清理半截文件() {
        let fake = FakeDest::new();
        fake.put("/115open/b/1.txt", b"ok");
        fake.put("/115open/b/2-risk.txt", b"boom");
        *fake.risk_on.lock().unwrap() = Some("2-risk".to_string());

        let dst = tempfile::tempdir().unwrap();
        let (ctx, _log) = test_restore_ctx(fast_policy());
        let res = restore_mirror(
            &ctx,
            &fake,
            "镜像",
            "/115open/b",
            None,
            &dst.path().to_string_lossy(),
            false,
            false,
        )
        .await;
        assert!(matches!(res, Err(RunAbort::RiskControl(_))));
        assert!(dst.path().join("1.txt").exists());
        assert!(!dst.path().join("2-risk.txt").exists());
        assert!(!dst.path().join("2-risk.txt.qmpart").exists());
    }

    #[tokio::test]
    async fn 归档流式解压往返验证() {
        if !program_available("tar").await || !program_available("zstd").await {
            return;
        }
        // 先用正向 Pipeline 打一个真实的 tar.zst 放进 FakeDest
        let src = tempfile::tempdir().unwrap();
        let folder = src.path().join("docs");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("note.txt"), b"quantumark-restore-ok").unwrap();

        let mut pipe = Pipeline::start(vec![
            StageSpec::new(
                "tar",
                vec![
                    "-cf".into(),
                    "-".into(),
                    "-C".into(),
                    src.path().display().to_string(),
                    "docs".into(),
                ],
            ),
            StageSpec::new("zstd", vec!["-3".into(), "-q".into()]),
        ])
        .unwrap();
        let mut reader = pipe.take_reader();
        let mut archive_bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut archive_bytes)
            .await
            .unwrap();
        pipe.finish().await.unwrap();

        let fake = FakeDest::new();
        fake.put("/115open/arch/20261212-030000.tar.zst", &archive_bytes);

        let dst = tempfile::tempdir().unwrap();
        let (ctx, _log) = test_restore_ctx(fast_policy());
        restore_archive(
            &ctx,
            &fake,
            "文档归档",
            "/115open/arch/20261212-030000.tar.zst",
            &dst.path().to_string_lossy(),
            false,
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read(dst.path().join("docs/note.txt")).unwrap(),
            b"quantumark-restore-ok"
        );
    }

    #[tokio::test]
    async fn 扫描云端归档与mysql多库版本排序正确() {
        let fake = FakeDest::new();
        fake.put("/115open/arch/20261210-010000.tar.zst", b"old");
        fake.put("/115open/arch/20261212-010000.tar.zst.age", b"new");
        fake.put("/115open/arch/20261212-010000.tar.zst.bmpart", b"tmp");

        let vers = scan_archive_versions(&fake, "/115open/arch").await.unwrap();
        assert_eq!(vers.len(), 2);
        assert_eq!(vers[0].name, "20261212-010000.tar.zst.age");
        assert!(vers[0].encrypted);
        assert_eq!(vers[1].name, "20261210-010000.tar.zst");

        fake.put("/115open/mysql/app/app-20261211-040000.sql.zst", b"sql-old");
        fake.put("/115open/mysql/app/app-20261212-040000.sql.zst", b"sql-new");
        fake.put(
            "/115open/mysql/shop/shop-20261212-040000.sql.zst.age",
            b"shop-enc",
        );

        let dbs = scan_mysql_dump_versions(&fake, "/115open/mysql", 0, false)
            .await
            .unwrap();
        assert_eq!(dbs.len(), 2);
        assert_eq!(dbs[0].database, "app");
        assert_eq!(dbs[0].versions[0].name, "app-20261212-040000.sql.zst");
        assert_eq!(dbs[1].database, "shop");
        assert!(dbs[1].versions[0].encrypted);
    }

    #[tokio::test]
    async fn 完整计划同时还原配置和镜像文件() {
        let db_dir = tempfile::tempdir().unwrap();
        let store = Store::open(&db_dir.path().join("t.db")).unwrap();
        let sealer = Sealer::from_key([3u8; 32]);
        let fake = FakeDest::new();
        fake.put("/115open/photos/p1.jpg", b"jpeg-data");

        let target = tempfile::tempdir().unwrap();
        let manifest = Manifest {
            schema_version: 1,
            app_version: "0.1.7".into(),
            updated_at: now(),
            destination: ManifestDest {
                name: "cd2".into(),
                kind: "clouddrive2".into(),
                address: "http://192.168.8.114:19798".into(),
                root: "/115open".into(),
            },
            policy: Policy::default(),
            jobs: vec![ManifestJob {
                name: "照片".into(),
                enabled: true,
                kind: "mirror".into(),
                remote_dir: "/115open/photos".into(),
                cron: Some("0 2 * * *".into()),
                keep: None,
                options: serde_json::json!({"source": "/host/photos"}),
                has_mysql_password: false,
            }],
        };

        let plan = RestorePlan {
            address: "http://192.168.8.114:19798".into(),
            root: "/115open".into(),
            secret: DestSecret::Token {
                token: "tok".into(),
            },
            import_config: Some(ImportConfigPlan {
                manifest,
                job_names: None,
                apply_policy: false,
                remap: None,
            }),
            items: vec![RestoreItem::Mirror {
                label: "照片".into(),
                remote_dir: "/115open/photos".into(),
                subdir: None,
                target_dir: target.path().to_string_lossy().to_string(),
                overwrite_same_size: false,
                job_name: None,
            }],
            mysql_password: None,
            age_identity: None,
        };

        let (ctx, _log) = test_restore_ctx(fast_policy());
        run_plan(&ctx, &fake, &store, &sealer, &plan).await.unwrap();

        let stats = ctx.stats_snapshot();
        assert_eq!(stats.items_total, 2);
        assert_eq!(stats.items_done, 2);
        assert_eq!(stats.jobs_imported, 1);
        assert_eq!(stats.files_restored, 1);
        assert_eq!(
            std::fs::read(target.path().join("p1.jpg")).unwrap(),
            b"jpeg-data"
        );
        let jobs = store.list_jobs().unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(!jobs[0].enabled);
        // 没说明这一项属于哪个任务，不能替任何任务回填索引
        assert_eq!(stats.files_indexed, 0);
        assert!(store.load_files(jobs[0].id).unwrap().is_empty());
    }

    fn sample_mirror_manifest(source: &str) -> Manifest {
        Manifest {
            schema_version: 1,
            app_version: "0.1.7".into(),
            updated_at: now(),
            destination: ManifestDest {
                name: "cd2".into(),
                kind: "clouddrive2".into(),
                address: "http://192.168.8.114:19798".into(),
                root: "/115open".into(),
            },
            policy: Policy::default(),
            jobs: vec![ManifestJob {
                name: "照片".into(),
                enabled: true,
                kind: "mirror".into(),
                remote_dir: "/115open/photos".into(),
                cron: Some("0 2 * * *".into()),
                keep: None,
                options: serde_json::json!({
                    "source": source, "include": [], "exclude": ["*.bmpart"],
                    "sync_delete": false,
                }),
                has_mysql_password: false,
            }],
        }
    }

    fn mirror_plan(target: &Path, remap: bool, subdir: Option<&str>) -> RestorePlan {
        RestorePlan {
            address: "http://192.168.8.114:19798".into(),
            root: "/115open".into(),
            secret: DestSecret::Token {
                token: "tok".into(),
            },
            import_config: Some(ImportConfigPlan {
                manifest: sample_mirror_manifest("/host/photos"),
                job_names: None,
                apply_policy: false,
                remap: remap.then(|| ImportRemap {
                    sources: vec![crate::manifest::JobSourceRemap {
                        name: "照片".into(),
                        source: target.to_string_lossy().to_string(),
                    }],
                    ..Default::default()
                }),
            }),
            items: vec![RestoreItem::Mirror {
                label: "照片".into(),
                remote_dir: "/115open/photos".into(),
                subdir: subdir.map(str::to_string),
                target_dir: target.to_string_lossy().to_string(),
                overwrite_same_size: false,
                job_name: Some("照片".into()),
            }],
            mysql_password: None,
            age_identity: None,
        }
    }

    #[tokio::test]
    async fn 换机迁移回填索引后备份任务首跑不读云端也不重传() {
        let db_dir = tempfile::tempdir().unwrap();
        let store = Store::open(&db_dir.path().join("t.db")).unwrap();
        let sealer = Sealer::from_key([3u8; 32]);
        let fake = Arc::new(FakeDest::new());
        fake.put("/115open/photos/p1.jpg", b"jpeg-data");
        fake.put("/115open/photos/sub/p2.jpg", b"second-photo");
        fake.put("/115open/photos/p2.jpg.bmpart", b"half");

        let target = tempfile::tempdir().unwrap();
        let (ctx, _log) = test_restore_ctx(fast_policy());
        run_plan(
            &ctx,
            fake.as_ref(),
            &store,
            &sealer,
            &mirror_plan(target.path(), true, None),
        )
        .await
        .unwrap();

        assert_eq!(ctx.stats_snapshot().files_indexed, 2);
        let job = store.job_by_name("照片").unwrap().unwrap();
        // 迁移设置把任务源目录指到了数据恢复出来的位置
        assert_eq!(
            serde_json::from_str::<Value>(&job.options_json).unwrap()["source"],
            target.path().to_string_lossy().as_ref()
        );

        let rows = store.load_files(job.id).unwrap();
        let mut rels: Vec<_> = rows.iter().map(|r| r.rel.as_str()).collect();
        rels.sort();
        assert_eq!(rels, vec!["p1.jpg", "sub/p2.jpg"]);
        assert!(
            rows.iter()
                .any(|r| r.remote_path == "/115open/photos/sub/p2.jpg" && r.size == 12)
        );
        // 扫描时确认存在的云端目录一并记下，省得首跑再逐个查询
        let mut dirs = store.load_dirs(job.id).unwrap();
        dirs.sort();
        assert_eq!(dirs, vec!["/115open/photos", "/115open/photos/sub"]);

        // 启用任务后的第一次备份：索引已就位，不读云端目录、不上传，全部判为未变化
        let dest: Arc<dyn Destination> = fake.clone();
        let (job_ctx, _job_log) = crate::jobs::fake::test_ctx(fast_policy());
        let opts = serde_json::from_str::<crate::model::MirrorOptions>(&job.options_json).unwrap();
        // 恢复阶段自己列过云端目录，这里只看备份任务有没有新增列目录
        let listed_before = fake.list_count();
        crate::jobs::mirror::run(&job_ctx, &dest, &store, job.id, &job.remote_dir, &opts)
            .await
            .unwrap();
        let stats = job_ctx.stats_snapshot();
        assert_eq!(fake.list_count(), listed_before, "回填后不应再做首次认领");
        assert_eq!(fake.upload_count(), 0, "已恢复的文件不应重传");
        assert_eq!(stats.adopted, 0);
        assert_eq!(stats.skipped, 2);
    }

    #[tokio::test]
    async fn 任务源目录没跟着改时不回填索引() {
        let db_dir = tempfile::tempdir().unwrap();
        let store = Store::open(&db_dir.path().join("t.db")).unwrap();
        let sealer = Sealer::from_key([3u8; 32]);
        let fake = FakeDest::new();
        fake.put("/115open/photos/p1.jpg", b"jpeg-data");

        let target = tempfile::tempdir().unwrap();
        let (ctx, _log) = test_restore_ctx(fast_policy());
        run_plan(
            &ctx,
            &fake,
            &store,
            &sealer,
            &mirror_plan(target.path(), false, None),
        )
        .await
        .unwrap();

        // 任务源目录还是清单里的旧路径 /host/photos，和恢复目标对不上：索引必须保持为空
        assert_eq!(ctx.stats_snapshot().files_indexed, 0);
        let job = store.job_by_name("照片").unwrap().unwrap();
        assert!(store.load_files(job.id).unwrap().is_empty());
        assert!(store.load_dirs(job.id).unwrap().is_empty());
    }

    #[tokio::test]
    async fn 只恢复子目录时保持空索引留给首次认领() {
        let db_dir = tempfile::tempdir().unwrap();
        let store = Store::open(&db_dir.path().join("t.db")).unwrap();
        let sealer = Sealer::from_key([3u8; 32]);
        let fake = FakeDest::new();
        fake.put("/115open/photos/sub/p2.jpg", b"second-photo");

        let target = tempfile::tempdir().unwrap();
        let (ctx, _log) = test_restore_ctx(fast_policy());
        run_plan(
            &ctx,
            &fake,
            &store,
            &sealer,
            &mirror_plan(target.path(), true, Some("sub")),
        )
        .await
        .unwrap();

        assert!(target.path().join("p2.jpg").exists());
        assert_eq!(ctx.stats_snapshot().files_indexed, 0);
        let job = store.job_by_name("照片").unwrap().unwrap();
        assert!(store.load_files(job.id).unwrap().is_empty());
    }

    #[tokio::test]
    async fn 跳过已有文件时清掉半截临时文件() {
        let fake = FakeDest::new();
        fake.put("/115open/backup/a.txt", b"hello");

        let dst = tempfile::tempdir().unwrap();
        std::fs::write(dst.path().join("a.txt"), b"hello").unwrap();
        std::fs::write(dst.path().join("a.txt.qmpart"), b"hel").unwrap();

        let (ctx, _log) = test_restore_ctx(fast_policy());
        let outcome = restore_mirror(
            &ctx,
            &fake,
            "镜像",
            "/115open/backup",
            None,
            &dst.path().to_string_lossy(),
            false,
            false,
        )
        .await
        .unwrap();

        assert!(!dst.path().join("a.txt.qmpart").exists());
        assert_eq!(std::fs::read(dst.path().join("a.txt")).unwrap(), b"hello");
        // 已有的同大小文件也算已就位，会一起回填
        assert_eq!(outcome.files.len(), 1);
        assert_eq!(outcome.files[0].rel, "a.txt");
        let lm = std::fs::symlink_metadata(dst.path().join("a.txt")).unwrap();
        assert_eq!(outcome.files[0].mtime_ns, mtime_ns(&lm));
    }
}
