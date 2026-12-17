// 云端脱敏配置清单：灾后在新实例上快速还原任务列表与备份元信息。
//
// 约束：清单绝不保存任何密码、API Token 或 age 私钥；
// 还原后的备份任务强制停用（enabled = false），避免本地路径未就绪时定时任务误跑。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::destination::{DestError, Destination, UploadRequest, join_path, path_within_root};
use crate::model::{DestConfig, DestSecret, JobKind, JobSecret, Policy};
use crate::secrets::Sealer;
use crate::store::{Store, now};

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
/// 清单位于 `<目的地根路径>/quantumark/config/quantumark-manifest.json`。
/// `<根路径>/quantumark/` 是 QuantumArk 保留目录：config/ 放配置，后续其它程序数据也可放其下。
pub const MANIFEST_REL_DIR: &str = "quantumark/config";
pub const MANIFEST_FILE_NAME: &str = "quantumark-manifest.json";
/// 保留目录的首段名（仅根路径直属的这一层）。
pub const RESERVED_DIR_NAME: &str = "quantumark";
/// 旧版本清单位置 `<根路径>/_quantumark/manifest.json`：只读回退与清理，不再写入。
pub const LEGACY_MANIFEST_DIR_NAME: &str = "_quantumark";
pub const LEGACY_MANIFEST_FILE_NAME: &str = "manifest.json";
/// 读清单时的上限（正常清单几 KiB，上限 4 MiB 防止误读大文件）。
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub app_version: String,
    pub updated_at: i64,
    pub destination: ManifestDest,
    pub policy: Policy,
    pub jobs: Vec<ManifestJob>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestDest {
    pub name: String,
    pub kind: String,
    pub address: String,
    pub root: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestJob {
    pub name: String,
    pub enabled: bool,
    pub kind: String,
    pub remote_dir: String,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub keep: Option<i64>,
    pub options: Value,
    #[serde(default)]
    pub has_mysql_password: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncRecord {
    pub fingerprint: String,
    pub synced_at: i64,
    pub remote_path: String,
    /// 旧清单文件还没清理掉时记录（精确路径），下次手动同步再试
    #[serde(default)]
    pub pending_cleanup: Vec<String>,
    /// 需要用户手工处理时的说明（含完整路径与错误）
    #[serde(default)]
    pub cleanup_hint: Option<String>,
}

/// 换机迁移时对清单任务的改写。只作用于本次新导入的任务，不碰本地已有的同名任务。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ImportRemap {
    /// 按任务名改写源目录（目录镜像、目录归档、MySQL 的文件级方式）
    #[serde(default)]
    pub sources: Vec<JobSourceRemap>,
    /// 改写「连库导出」任务要连的数据库
    #[serde(default)]
    pub mysql_host: Option<String>,
    #[serde(default)]
    pub mysql_port: Option<u16>,
    #[serde(default)]
    pub mysql_user: Option<String>,
    /// 把这次填写的数据库密码加密保存到导入的「连库导出」任务
    #[serde(default)]
    pub save_mysql_password: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobSourceRemap {
    pub name: String,
    pub source: String,
}

pub fn validate_remap(remap: &ImportRemap) -> Result<(), String> {
    for s in &remap.sources {
        if s.name.trim().is_empty() {
            return Err("迁移设置里有一条没写任务名的源目录".to_string());
        }
        let src = s.source.trim();
        if src.is_empty() {
            return Err(format!("任务 {} 的新源目录不能为空", s.name));
        }
        if !src.starts_with('/') {
            return Err(format!(
                "任务 {} 的新源目录必须是以 / 开头的绝对路径（当前: {src}）",
                s.name
            ));
        }
    }
    if remap
        .mysql_host
        .as_deref()
        .is_some_and(|h| h.trim().is_empty())
    {
        return Err("新的数据库地址不能为空".to_string());
    }
    Ok(())
}

/// 导入清单时的参数。
pub struct ImportOptions<'a> {
    pub address: &'a str,
    pub root: &'a str,
    pub secret: &'a DestSecret,
    /// 只导入这些名字的任务；None 表示全部
    pub only_job_names: Option<&'a [String]>,
    pub apply_policy: bool,
    pub remap: Option<&'a ImportRemap>,
    /// 迁移设置要求保存密码时，写入「连库导出」任务的数据库密码
    pub new_mysql_password: Option<&'a str>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ImportSummary {
    pub destination_id: i64,
    pub destination_created: bool,
    pub jobs_created: u64,
    pub jobs_skipped: u64,
    pub policy_applied: bool,
    /// 源目录或数据库地址被改写的任务数
    pub remapped_jobs: u64,
    /// 是否把数据库密码保存进了导入的「连库导出」任务
    pub mysql_password_saved: bool,
    /// 导入的任务里，启用前需要用户确认的地方
    pub attention: Vec<ImportAttention>,
    /// 本次导入实际创建的任务 ID（供恢复完成后「核对后一键启用」使用，不含本地已有同名任务）
    pub job_ids: Vec<i64>,
}

/// 导入的任务在启用前需要确认的地方（数据恢复完成后才检查，避免误报）。
#[derive(Clone, Debug, Serialize)]
pub struct ImportAttention {
    pub job_id: i64,
    pub job_name: String,
    /// 文件类任务的源目录（启用时必须在本机存在）
    pub source: Option<String>,
    /// 连库导出任务没有可用的数据库密码
    pub missing_mysql_password: bool,
    /// 远端目录不在目的地根路径下（换机后 root 变深时可能出现）
    pub remote_dir_outside_root: bool,
    pub remote_dir: String,
    /// 连库导出任务的连接信息（补填密码时核对用；不含密码）
    pub mysql_host: Option<String>,
    pub mysql_port: Option<u16>,
    pub mysql_user: Option<String>,
    /// 禁用项的中文原因（供界面直接展示）
    pub reasons: Vec<String>,
}

pub fn manifest_dir(root: &str) -> String {
    join_path(root, MANIFEST_REL_DIR)
}

pub fn manifest_path(root: &str) -> String {
    join_path(&manifest_dir(root), MANIFEST_FILE_NAME)
}

pub fn legacy_manifest_path(root: &str) -> String {
    join_path(
        &join_path(root, LEGACY_MANIFEST_DIR_NAME),
        LEGACY_MANIFEST_FILE_NAME,
    )
}

/// `<根路径>/quantumark`：QuantumArk 保留子树（仅根路径直属的这一层）。
pub fn reserved_subtree(root: &str) -> String {
    join_path(root, RESERVED_DIR_NAME)
}

/// `path` 是否落在 `<root>/quantumark/` 保留子树内（等于保留目录本身也算）。
pub fn is_reserved_path(root: &str, path: &str) -> bool {
    path_within_root(path, &reserved_subtree(root))
}

/// 扫描 `remote_dir` 时是否需要跳过顶层的 `quantumark` 保留目录：
/// 仅当 `remote_dir` 等于根路径（或为根路径的祖先，即覆盖保留路径）时成立。
/// 用户目录更深层的同名子目录（如 `<root>/media/quantumark`）不受影响。
pub fn covers_reserved_subtree(root: &str, remote_dir: &str) -> bool {
    path_within_root(root, remote_dir)
}

fn sync_setting_key(dest_id: i64) -> String {
    format!("manifest_sync:{dest_id}")
}

pub fn get_sync_record(store: &Store, dest_id: i64) -> Option<SyncRecord> {
    store
        .get_setting(&sync_setting_key(dest_id))
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<SyncRecord>(&raw).ok())
}

fn save_sync_record(store: &Store, dest_id: i64, rec: &SyncRecord) -> Result<(), String> {
    let json = serde_json::to_string(rec).map_err(|e| format!("清单同步记录序列化失败: {e}"))?;
    store.set_setting(&sync_setting_key(dest_id), &json)
}

/// 从本地数据库构造指定目的地的脱敏配置清单（不含任何密文/凭据）。
pub fn build_manifest(store: &Store, dest_id: i64) -> Result<Manifest, String> {
    let dest = store
        .get_destination(dest_id)?
        .ok_or_else(|| "目的地不存在".to_string())?;
    let cfg = dest.config()?;
    let jobs: Vec<ManifestJob> = store
        .list_jobs()?
        .into_iter()
        .filter(|j| j.destination_id == dest_id)
        .map(|j| ManifestJob {
            name: j.name,
            enabled: j.enabled,
            kind: j.kind,
            remote_dir: j.remote_dir,
            cron: j.cron,
            keep: j.keep,
            options: serde_json::from_str(&j.options_json).unwrap_or(Value::Null),
            has_mysql_password: j.secret_sealed.is_some(),
        })
        .collect();

    Ok(Manifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        updated_at: now(),
        destination: ManifestDest {
            name: dest.name,
            kind: dest.kind,
            address: cfg.address,
            root: cfg.root,
        },
        policy: store.policy(),
        jobs,
    })
}

/// 稳定指纹（忽略 `updated_at` / `app_version`），用于判断是否需要重新上传清单。
pub fn fingerprint(m: &Manifest) -> String {
    #[derive(Serialize)]
    struct Core<'a> {
        schema_version: u32,
        destination: &'a ManifestDest,
        policy: &'a Policy,
        jobs: &'a [ManifestJob],
    }
    let core = Core {
        schema_version: m.schema_version,
        destination: &m.destination,
        policy: &m.policy,
        jobs: &m.jobs,
    };
    let bytes = serde_json::to_vec(&core).unwrap_or_default();
    // 64 位 FNV-1a 足够用于本地变更判重，无需引入额外加密哈希 crate
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// 同步结果：是否实际上传、记录与告警信息。
#[derive(Clone, Debug)]
pub struct SyncOutcome {
    pub uploaded: bool,
    pub record: SyncRecord,
    pub warning: Option<String>,
}

/// 清单发现结果（始终不致命；RiskControl/Permission 由调用方以 Err 上报）。
#[derive(Clone, Debug)]
pub struct ManifestLookup {
    pub manifest: Option<Manifest>,
    /// 实际命中路径；未命中时为预期默认路径
    pub path: String,
    /// "default" | "legacy" | "none"
    pub source: &'static str,
    /// 已检查的候选路径（含因已命中而跳过的说明由调用方展示）
    pub checked: Vec<String>,
    pub error: Option<String>,
    /// 是否发现旧位置清单（命中 legacy）
    pub legacy_hit: bool,
}

async fn stat_with_retry(
    dest: &dyn Destination,
    path: &str,
) -> Result<Option<crate::destination::RemoteEntry>, DestError> {
    match dest.stat(path).await {
        Err(DestError::Transient(_)) => dest.stat(path).await,
        other => other,
    }
}

async fn read_with_retry(
    dest: &dyn Destination,
    path: &str,
) -> Result<Vec<u8>, DestError> {
    match dest.read_small(path, MAX_MANIFEST_BYTES).await {
        Err(DestError::Transient(_)) => dest.read_small(path, MAX_MANIFEST_BYTES).await,
        other => other,
    }
}

fn parse_manifest_bytes(path: &str, bytes: &[u8]) -> Result<Manifest, DestError> {
    let manifest: Manifest = serde_json::from_slice(bytes)
        .map_err(|e| DestError::Other(format!("云端清单解析失败（{path}）: {e}")))?;
    if manifest.schema_version == 0 || manifest.schema_version > MANIFEST_SCHEMA_VERSION {
        return Err(DestError::Other(format!(
            "不支持的清单版本: {}（当前支持 <= {}）",
            manifest.schema_version, MANIFEST_SCHEMA_VERSION
        )));
    }
    Ok(manifest)
}

/// 从云端读取配置清单（结构化结果）：
/// 1. `stat` 新路径 `<root>/quantumark/config/quantumark-manifest.json`，为文件则读；解析失败/版本
///    不支持/路径被目录占用直接报错，不回退旧路径；
/// 2. 未命中时 `stat` 旧路径 `<root>/_quantumark/manifest.json`，命中则读并标 legacy；
/// 3. 都不存在 → 未找到，列出已检查路径。
///
/// 全程不 `list_dir`。`RiskControl`/`Permission` 立即返回 Err；`Transient` 重试一次后降级为
/// “未找到 + 非空 error”（不阻断手动浏览）。不追认未发布的 `<root>/quantumark-manifest.json`。
pub async fn discover_manifest(
    dest: &dyn Destination,
    root: &str,
) -> Result<ManifestLookup, DestError> {
    let default_path = manifest_path(root);
    let legacy_path = legacy_manifest_path(root);
    let mut checked = Vec::new();

    checked.push(default_path.clone());
    match stat_with_retry(dest, &default_path).await {
        Ok(Some(entry)) if entry.is_dir => {
            return Ok(ManifestLookup {
                error: Some(format!(
                    "云端清单路径 {default_path} 被同名目录占用，无法读取清单"
                )),
                manifest: None,
                path: default_path,
                source: "none",
                checked,
                legacy_hit: false,
            });
        }
        Ok(Some(_)) => {
            return match read_with_retry(dest, &default_path).await {
                Ok(bytes) => match parse_manifest_bytes(&default_path, &bytes) {
                    Ok(m) => Ok(ManifestLookup {
                        manifest: Some(m),
                        path: default_path,
                        source: "default",
                        checked,
                        error: None,
                        legacy_hit: false,
                    }),
                    Err(e) => Ok(ManifestLookup {
                        manifest: None,
                        path: default_path,
                        source: "none",
                        checked,
                        error: Some(e.message().to_string()),
                        legacy_hit: false,
                    }),
                },
                Err(e @ (DestError::RiskControl(_) | DestError::Permission(_))) => Err(e),
                Err(e) => Ok(ManifestLookup {
                    error: Some(format!(
                        "读取云端清单 {default_path} 失败（已重试一次）: {e}"
                    )),
                    manifest: None,
                    path: default_path,
                    source: "none",
                    checked,
                    legacy_hit: false,
                }),
            };
        }
        Ok(None) => {}
        Err(e @ (DestError::RiskControl(_) | DestError::Permission(_))) => return Err(e),
        Err(e) => {
            return Ok(ManifestLookup {
                error: Some(format!(
                    "查询云端清单路径 {default_path} 失败（已重试一次）: {e}"
                )),
                manifest: None,
                path: default_path,
                source: "none",
                checked,
                legacy_hit: false,
            });
        }
    }

    // 新路径未命中，回退旧路径
    checked.push(legacy_path.clone());
    match stat_with_retry(dest, &legacy_path).await {
        Ok(Some(entry)) if entry.is_dir => {}
        Ok(Some(_)) => match read_with_retry(dest, &legacy_path).await {
            Ok(bytes) => match parse_manifest_bytes(&legacy_path, &bytes) {
                Ok(m) => {
                    return Ok(ManifestLookup {
                        manifest: Some(m),
                        path: legacy_path,
                        source: "legacy",
                        checked,
                        error: None,
                        legacy_hit: true,
                    });
                }
                Err(e) => {
                    return Ok(ManifestLookup {
                        manifest: None,
                        path: default_path,
                        source: "none",
                        checked,
                        error: Some(e.message().to_string()),
                        legacy_hit: false,
                    });
                }
            },
            Err(e @ (DestError::RiskControl(_) | DestError::Permission(_))) => return Err(e),
            Err(e) => {
                return Ok(ManifestLookup {
                    manifest: None,
                    path: default_path,
                    source: "none",
                    checked,
                    error: Some(format!(
                        "读取旧位置云端清单 {legacy_path} 失败（已重试一次）: {e}"
                    )),
                    legacy_hit: false,
                });
            }
        },
        Ok(None) => {}
        Err(e @ (DestError::RiskControl(_) | DestError::Permission(_))) => return Err(e),
        Err(e) => {
            return Ok(ManifestLookup {
                manifest: None,
                path: default_path,
                source: "none",
                checked,
                error: Some(format!(
                    "查询旧位置云端清单 {legacy_path} 失败（已重试一次）: {e}"
                )),
                legacy_hit: false,
            });
        }
    }

    Ok(ManifestLookup {
        manifest: None,
        path: default_path,
        source: "none",
        checked,
        error: None,
        legacy_hit: false,
    })
}

/// 读回云端清单（新路径优先，回退旧路径）；不存在时返回 Ok(None)，解析/读取失败返回 Err。
#[cfg(test)]
pub async fn fetch_manifest(
    dest: &dyn Destination,
    root: &str,
) -> Result<Option<Manifest>, DestError> {
    let lookup = discover_manifest(dest, root).await?;
    match (lookup.manifest, lookup.error) {
        (Some(m), _) => Ok(Some(m)),
        (None, Some(e)) => Err(DestError::Other(e)),
        (None, None) => Ok(None),
    }
}

async fn upload_manifest(
    dest: &dyn Destination,
    dir: &str,
    path: &str,
    payload: Vec<u8>,
    expect_existing: bool,
) -> Result<(), DestError> {
    let len = payload.len() as u64;
    let make_req = |payload: Vec<u8>| UploadRequest {
        dst_path: path,
        reader: Box::new(std::io::Cursor::new(payload)),
        expected_len: Some(len),
        expect_existing,
        progress: Arc::new(AtomicU64::new(0)),
        cancel: Arc::new(AtomicBool::new(false)),
        immediate: true,
    };
    // 正常路径：stage_upload 在父目录缺失时会自动 ensure_dir 并重试；
    // 若回退后仍失败（或错误不是 NotFound 没触发回退），显式建目录后重试上传一次。
    match dest.upload(make_req(payload.clone())).await {
        Ok(_) => Ok(()),
        Err(e @ DestError::RiskControl(_)) => Err(e),
        Err(first) => {
            match dest.ensure_dir(dir).await {
                Ok(()) => {}
                Err(e @ DestError::RiskControl(_)) => return Err(e),
                Err(_) => {}
            }
            dest.upload(make_req(payload)).await.map(|_| ()).map_err(|e| {
                let _ = &first;
                e
            })
        }
    }
}

/// 删除一个精确的旧清单文件（best-effort）：必须是文件且能解析为合法清单才删；
/// 返回 None 表示已处理（删掉或不存在），Some(告警) 表示保留并需手工处理。
async fn remove_old_manifest_file(dest: &dyn Destination, path: &str) -> Option<String> {
    let entry = match dest.stat(path).await {
        Ok(Some(e)) => e,
        Ok(None) => return None,
        Err(DestError::NotFound(_)) => return None,
        Err(e) => return Some(format!("检查旧清单 {path} 失败: {e}（保留，请手工删除）")),
    };
    if entry.is_dir {
        return None;
    }
    match dest.read_small(path, MAX_MANIFEST_BYTES).await {
        Ok(bytes) => {
            if parse_manifest_bytes(path, &bytes).is_err() {
                return Some(format!(
                    "旧清单 {path} 无法解析为合法配置清单，未自动删除，请手工确认后删除"
                ));
            }
        }
        Err(DestError::NotFound(_)) => return None,
        Err(e) => {
            return Some(format!("读取旧清单 {path} 校验失败: {e}（保留，请手工删除）"));
        }
    }
    match dest.delete(path).await {
        Ok(()) | Err(DestError::NotFound(_)) => None,
        Err(DestError::RiskControl(m)) => Some(format!("删除旧清单 {path} 遇风控/限流: {m}（保留）")),
        Err(e) => Some(format!("删除旧清单 {path} 失败: {e}（请手工删除）")),
    }
}

/// 删除精确的 `.bmpart` 临时文件（仅 stat 存在即删，不尝试解析）。
async fn remove_old_tmp_file(dest: &dyn Destination, path: &str) -> Option<String> {
    match dest.stat(path).await {
        Ok(Some(e)) if !e.is_dir => match dest.delete(path).await {
            Ok(()) | Err(DestError::NotFound(_)) => None,
            Err(DestError::RiskControl(m)) => {
                Some(format!("删除残留临时文件 {path} 遇风控/限流: {m}（保留）"))
            }
            Err(e) => Some(format!("删除残留临时文件 {path} 失败: {e}（请手工删除）")),
        },
        Ok(_) => None,
        Err(DestError::NotFound(_)) => None,
        Err(e) => Some(format!("检查残留临时文件 {path} 失败: {e}")),
    }
}

/// 旧目录清理：仅当旧目录在当前 root 之内、确认是目录且列出来恰好为空才删目录本身。
/// 目录在当前 root 之外只提示手工删除完整路径，不列目录。
async fn cleanup_legacy_dir(
    dest: &dyn Destination,
    root: &str,
    dir: &str,
    hints: &mut Vec<String>,
) -> bool {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() || dir == "/" {
        return false;
    }
    if !path_within_root(dir, root) {
        hints.push(format!(
            "旧配置目录 {dir}/ 位于当前根路径之外，未自动清理，请确认后手工删除"
        ));
        return false;
    }
    match dest.stat(dir).await {
        Ok(Some(e)) if e.is_dir => {}
        Ok(_) => return false,
        Err(e) => {
            hints.push(format!("检查旧配置目录 {dir} 失败: {e}（如需清理请手工删除）"));
            return false;
        }
    }
    match dest.list_dir(dir).await {
        Ok(entries) if entries.is_empty() => match dest.delete(dir).await {
            Ok(()) | Err(DestError::NotFound(_)) => true,
            Err(e) => {
                hints.push(format!("删除空目录 {dir} 失败: {e}（请手工删除）"));
                false
            }
        },
        Ok(_) => {
            hints.push(format!("旧配置目录 {dir} 内仍有文件，未删除，请手工确认"));
            false
        }
        Err(e) => {
            hints.push(format!("列出旧配置目录 {dir} 失败: {e}（请手工删除）"));
            false
        }
    }
}

/// 将指定目的地的配置清单同步到云端 `<root>/quantumark/config/quantumark-manifest.json`。
///
/// - `force = false`：仅当“指纹相同 + 上次路径等于预期路径 + 云端文件确实存在”三者都满足才跳过；
///   跳过判定的 stat 遇风控/权限/网络错误只告警跳过，不重传。
/// - `force = true`（手动「同步清单」）：始终重传，并在有“旧目录待清理”时尝试一次性清理旧目录。
/// - 写入成功后再更新 `SyncRecord` 并按旧记录精确清理旧清单文件（不可解析的不删，只提示）。
pub async fn sync_to_destination(
    store: &Store,
    dest: &dyn Destination,
    dest_id: i64,
    force: bool,
) -> Result<SyncOutcome, DestError> {
    let manifest = build_manifest(store, dest_id).map_err(DestError::Other)?;
    let fp = fingerprint(&manifest);
    let root = manifest.destination.root.clone();
    let path = manifest_path(&root);
    let prev = get_sync_record(store, dest_id);

    if !force {
        if let Some(p) = &prev {
            if p.fingerprint == fp && p.remote_path == path {
                // 云端文件还在才跳过；被误删则重传重建。
                match dest.stat(&path).await {
                    Ok(Some(e)) if !e.is_dir => {
                        return Ok(SyncOutcome {
                            uploaded: false,
                            record: p.clone(),
                            warning: None,
                        });
                    }
                    Ok(Some(_)) => {
                        // 路径被目录占用：按需要重传处理（上传会报错）
                    }
                    Ok(None) | Err(DestError::NotFound(_)) => {}
                    Err(DestError::RiskControl(m)) => {
                        return Ok(SyncOutcome {
                            uploaded: false,
                            record: p.clone(),
                            warning: Some(format!(
                                "检查云端配置清单时遇风控/限流（{m}），本次跳过清单同步（不影响备份）"
                            )),
                        });
                    }
                    Err(e) => {
                        return Ok(SyncOutcome {
                            uploaded: false,
                            record: p.clone(),
                            warning: Some(format!(
                                "检查云端配置清单失败（{e}），本次跳过清单同步（不影响备份）"
                            )),
                        });
                    }
                }
            }
        }
    }

    let dir = manifest_dir(&root);
    let payload = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| DestError::Other(format!("清单序列化失败: {e}")))?;
    // 云端有没有旧清单要看云端，不能只看本地有没有同步记录。
    let expect_existing = match dest.stat(&path).await {
        Ok(Some(e)) => !e.is_dir,
        Ok(None) | Err(DestError::NotFound(_)) | Err(DestError::Transient(_)) | Err(DestError::Other(_)) => false,
        Err(e) => return Err(e),
    };
    upload_manifest(dest, &dir, &path, payload, expect_existing).await?;

    // 写成功后才更新记录 / 清理旧文件
    let mut warnings: Vec<String> = Vec::new();
    let mut files_to_clean: Vec<String> = Vec::new();
    let mut dirs_to_clean: Vec<String> = Vec::new();
    if let Some(p) = &prev {
        if p.remote_path != path {
            files_to_clean.push(p.remote_path.clone());
            dirs_to_clean.push(
                crate::destination::split_path(&p.remote_path)
                    .0
                    .trim_end_matches('/')
                    .to_string(),
            );
        }
        // 上次没清理掉的旧文件继续尝试
        files_to_clean.extend(p.pending_cleanup.iter().cloned());
    }
    // 注意：pending_cleanup 里的 "xxx/" 目录项也参与目录提示（见 dirs_from_pending）
    let pending_dirs: Vec<String> = prev
        .as_ref()
        .map(|p| {
            p.pending_cleanup
                .iter()
                .filter(|x| x.ends_with('/'))
                .map(|x| x.trim_end_matches('/').to_string())
                .collect()
        })
        .unwrap_or_default();
    dirs_to_clean.extend(pending_dirs);
    let legacy_path = legacy_manifest_path(&root);
    // 旧目录（_quantumark/）的清理提示只看它是否存在（旧清单文件已被删时也要提示空目录）
    let legacy_dir = crate::destination::split_path(&legacy_path)
        .0
        .trim_end_matches('/')
        .to_string();
    if legacy_path != path && !files_to_clean.contains(&legacy_path) {
        files_to_clean.push(legacy_path.clone());
        dirs_to_clean.push(legacy_dir.clone());
    } else if legacy_path != path {
        dirs_to_clean.push(legacy_dir.clone());
    }
    // 去重保序；当前目标路径永不删
    let mut seen = std::collections::HashSet::new();
    files_to_clean.retain(|p| p != &path && seen.insert(p.clone()));
    dirs_to_clean.sort();
    dirs_to_clean.dedup();

    let mut still_pending: Vec<String> = Vec::new();
    for old in &files_to_clean {
        // 先删确切的旧清单文件（不可解析则不删并提示）；再删它的 .bmpart 残留
        if let Some(w) = remove_old_manifest_file(dest, old).await {
            warnings.push(w);
            still_pending.push(old.clone());
            continue;
        }
        if let Some(w) = remove_old_tmp_file(dest, &format!("{old}.bmpart")).await {
            warnings.push(w);
            still_pending.push(old.clone());
        }
    }

    if force {
        // 仅用户手动「同步清单」时尝试清理旧 _quantumark 目录（root 内、恰好为空才删）
        for d in &dirs_to_clean {
            let (_, dir_name) = crate::destination::split_path(d);
            if dir_name != LEGACY_MANIFEST_DIR_NAME {
                continue;
            }
            let mut hints = Vec::new();
            let _ = cleanup_legacy_dir(dest, &root, d, &mut hints).await;
            if !hints.is_empty() {
                // 清理未成功：记下目录标记，下次手动同步重试
                still_pending.push(format!("{d}/"));
            }
            warnings.extend(hints);
        }
    } else {
        for d in &dirs_to_clean {
            let (_, dir_name) = crate::destination::split_path(d);
            if dir_name == LEGACY_MANIFEST_DIR_NAME {
                warnings.push(format!(
                    "旧目录 {d}/ 如为空，可在目的地页点「同步清单」清理，或手工删除"
                ));
            }
        }
    }

    let rec = SyncRecord {
        fingerprint: fp,
        synced_at: manifest.updated_at,
        remote_path: path,
        pending_cleanup: still_pending,
        cleanup_hint: if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("；"))
        },
    };
    save_sync_record(store, dest_id, &rec).map_err(DestError::Other)?;
    Ok(SyncOutcome {
        uploaded: true,
        record: rec,
        warning: if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("；"))
        },
    })
}

/// 将清单里的目的地、任务与策略安全导入本地数据库。
///
/// - 目的地按 `(address, root)` 匹配复用；找不到时新建并加密保存本次输入的凭据。
/// - 任务按名称幂等导入（已存在同名任务则跳过），新导入的任务**一律停用（enabled = false）**。
/// - 新机器的 CD2 根路径与清单不同时，任务的远端目录跟着换到新根路径下。
pub fn import_manifest(
    store: &Store,
    sealer: &Sealer,
    manifest: &Manifest,
    opts: &ImportOptions<'_>,
) -> Result<ImportSummary, String> {
    let norm_addr = crate::cd2::client::normalize_address(opts.address);
    let norm_root = opts.root.trim().trim_end_matches('/').to_string();
    if let Some(remap) = opts.remap {
        validate_remap(remap)?;
    }
    let save_mysql_password = opts.remap.is_some_and(|r| r.save_mysql_password)
        && opts.new_mysql_password.is_some_and(|p| !p.is_empty());

    let existing_dests = store.list_destinations()?;
    let (destination_id, destination_created) = if let Some(found) =
        existing_dests.iter().find(|d| {
            d.config()
                .map(|c| {
                    crate::cd2::client::normalize_address(&c.address) == norm_addr
                        && c.root.trim_end_matches('/') == norm_root
                })
                .unwrap_or(false)
        }) {
        (found.id, false)
    } else {
        let base_name = if manifest.destination.name.trim().is_empty() {
            "recovered-cd2"
        } else {
            manifest.destination.name.trim()
        };
        let mut name = base_name.to_string();
        let mut suffix = 2u32;
        while existing_dests.iter().any(|d| d.name == name) {
            name = format!("{base_name}-{suffix}");
            suffix += 1;
        }
        let cfg = DestConfig {
            address: norm_addr,
            root: norm_root.clone(),
        };
        let cfg_json = serde_json::to_string(&cfg).map_err(|e| format!("配置序列化失败: {e}"))?;
        let secret_json =
            serde_json::to_string(opts.secret).map_err(|e| format!("凭据序列化失败: {e}"))?;
        let sealed = sealer.seal(&secret_json)?;
        let id = store.insert_destination(&name, "clouddrive2", &cfg_json, Some(&sealed))?;
        (id, true)
    };

    let existing_jobs = store.list_jobs()?;
    let mut jobs_created = 0u64;
    let mut jobs_skipped = 0u64;
    let mut remapped_jobs = 0u64;
    let mut mysql_password_saved = false;
    let mut attention = Vec::new();
    let mut job_ids: Vec<i64> = Vec::new();
    for job in &manifest.jobs {
        if let Some(allow) = opts.only_job_names {
            if !allow.iter().any(|n| n == &job.name) {
                continue;
            }
        }
        if JobKind::parse(&job.kind).is_err() {
            jobs_skipped += 1;
            continue;
        }
        if existing_jobs.iter().any(|j| j.name == job.name) {
            jobs_skipped += 1;
            continue;
        }
        let (options, change) = apply_remap(job, opts.remap)?;
        let opts_json = serde_json::to_string(&options)
            .map_err(|e| format!("任务 {} 参数序列化失败: {e}", job.name))?;
        let is_dump = job.kind == "mysql" && options_mode(&options) == "dump";
        let sealed = if is_dump && save_mysql_password {
            let secret_json = serde_json::to_string(&JobSecret {
                mysql_password: opts.new_mysql_password.map(str::to_string),
            })
            .map_err(|e| format!("数据库密码序列化失败: {e}"))?;
            Some(sealer.seal(&secret_json)?)
        } else {
            None
        };
        let remote_dir = remap_remote_dir(&job.remote_dir, &manifest.destination.root, &norm_root);
        let outside_root = !path_within_root(&remote_dir, &norm_root);
        // 灾后还原的任务一律停用调度，避免本地目录为空或路径未就绪时自动触发
        let new_id = store.insert_job(
            &job.name,
            false,
            &job.kind,
            destination_id,
            &remote_dir,
            job.cron.as_deref(),
            job.keep,
            &opts_json,
            sealed.as_deref(),
        )?;
        job_ids.push(new_id);
        jobs_created += 1;
        if change.is_some() {
            remapped_jobs += 1;
        }
        mysql_password_saved |= sealed.is_some();
        let file_based = match job.kind.as_str() {
            "mirror" | "archive" => true,
            "mysql" => !is_dump,
            _ => false,
        };
        let source = options
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let missing_pw = is_dump && sealed.is_none();
        let mut reasons: Vec<String> = Vec::new();
        if outside_root {
            reasons.push(format!(
                "远端目录 {remote_dir} 不在新根路径 {norm_root} 之下，请先把任务远端目录改到新根路径下再启用"
            ));
        }
        if missing_pw {
            reasons.push("是连库导出任务，启用前请填写数据库密码".to_string());
        }
        let (mysql_host, mysql_port, mysql_user) = if is_dump {
            (
                options.get("host").and_then(Value::as_str).map(str::to_string),
                options.get("port").and_then(Value::as_u64).map(|p| p as u16),
                options.get("user").and_then(Value::as_str).map(str::to_string),
            )
        } else {
            (None, None, None)
        };
        attention.push(ImportAttention {
            job_id: new_id,
            job_name: job.name.clone(),
            source: if file_based { source } else { None },
            missing_mysql_password: missing_pw,
            remote_dir_outside_root: outside_root,
            remote_dir: remote_dir.clone(),
            mysql_host,
            mysql_port,
            mysql_user,
            reasons,
        });
    }

    let mut policy_applied = false;
    if opts.apply_policy {
        store.set_policy(&manifest.policy)?;
        policy_applied = true;
    }

    Ok(ImportSummary {
        destination_id,
        destination_created,
        jobs_created,
        jobs_skipped,
        policy_applied,
        remapped_jobs,
        mysql_password_saved,
        attention,
        job_ids,
    })
}

fn options_mode(options: &Value) -> String {
    let mode = options
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if mode.is_empty() {
        "dump".to_string()
    } else {
        mode
    }
}

fn opt_text(obj: &serde_json::Map<String, Value>, key: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn normalize_dir(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 按迁移设置改写一个任务的位置信息，返回 (新参数, 改动说明)。
fn apply_remap(
    job: &ManifestJob,
    remap: Option<&ImportRemap>,
) -> Result<(Value, Option<String>), String> {
    let Some(remap) = remap else {
        return Ok((job.options.clone(), None));
    };
    let mut opts = job.options.clone();
    if opts.is_null() {
        opts = Value::Object(Default::default());
    }
    let Value::Object(obj) = &mut opts else {
        return Ok((job.options.clone(), None));
    };
    let kind = job.kind.as_str();
    let mode = options_mode(&job.options);
    let mut change = None;

    let file_based = match kind {
        "mirror" | "archive" => true,
        "mysql" => mode != "dump",
        _ => false,
    };
    if file_based {
        let new_source = remap
            .sources
            .iter()
            .find(|s| s.name == job.name)
            .map(|s| normalize_dir(&s.source))
            .unwrap_or_default();
        let old_source = opt_text(obj, "source");
        if !new_source.is_empty() && new_source != normalize_dir(&old_source) {
            obj.insert("source".into(), Value::String(new_source.clone()));
            // 回收目录必须留在源目录之外；换过源目录后它可能落进去，这时直接清掉
            let trash = normalize_dir(&opt_text(obj, "local_trash"));
            let base = format!("{new_source}/");
            if trash == new_source || trash.starts_with(&base) {
                obj.insert("local_trash".into(), Value::Null);
            }
            change = Some(format!("源目录 {old_source} → {new_source}"));
        }
    }

    if kind == "mysql" && mode == "dump" {
        let old_host = opt_text(obj, "host");
        let old_port = opt_text(obj, "port").parse::<u16>().unwrap_or(3306);
        let old_user = opt_text(obj, "user");
        let new_host = remap
            .mysql_host
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        let new_port = remap.mysql_port.unwrap_or(old_port);
        let new_user = match remap.mysql_user.as_deref().map(str::trim) {
            Some(u) if !u.is_empty() => u,
            _ => old_user.as_str(),
        };
        if (!new_host.is_empty() && new_host != old_host)
            || new_port != old_port
            || new_user != old_user
        {
            if !new_host.is_empty() {
                obj.insert("host".into(), Value::String(new_host.to_string()));
            }
            obj.insert("port".into(), Value::from(new_port));
            obj.insert("user".into(), Value::String(new_user.to_string()));
            change = Some(format!(
                "数据库 {old_host}:{old_port} → {new_host}:{new_port}"
            ));
        }
    }

    Ok((opts, change))
}

/// 新机器上 CD2 的根路径和清单里不同（比如 /115open → /115）时，把远端目录换到新根路径下。
///
/// 保护：
/// - `remote_dir` 已经等于 `new_root` 或在其之下（按边界判断）时原样保留，避免
///   `/115open/backup` → `/115open/backup/backup` 这种重复拼前缀；
/// - `new_root` 是 `old_root` 的后代、而 `remote_dir` 在 `old_root` 下却不在 `new_root` 下时
///   （如 `/115open/other` 对 `/115open/backup`），数据不在新根路径下，原样保留由导入关注项提示。
pub fn remap_remote_dir(remote_dir: &str, old_root: &str, new_root: &str) -> String {
    let old_root = old_root.trim().trim_end_matches('/');
    let new_root = new_root.trim().trim_end_matches('/');
    let dir = remote_dir.trim().trim_end_matches('/');
    if old_root.is_empty() || old_root == new_root {
        return remote_dir.to_string();
    }
    if path_within_root(remote_dir, new_root) {
        return remote_dir.to_string();
    }
    if path_within_root(new_root, old_root) {
        // 新根是旧根的后代：只重映射真正在 new_root 下的目录（上面已处理），其余不动
        return remote_dir.to_string();
    }
    match dir.strip_prefix(old_root) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{new_root}{rest}"),
        _ => remote_dir.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::fake::FakeDest;

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        (dir, store)
    }

    #[tokio::test]
    async fn 清单脱敏构建同步与增量跳过() {
        let (_dir, store) = temp_store();
        let sealer = Sealer::from_key([9u8; 32]);
        let secret_sealed = sealer
            .seal(r#"{"kind":"token","token":"SUPER_SECRET_TOKEN_XYZ"}"#)
            .unwrap();
        let dest_id = store
            .insert_destination(
                "cd2",
                "clouddrive2",
                r#"{"address":"http://192.168.8.114:19798","root":"/115open"}"#,
                Some(&secret_sealed),
            )
            .unwrap();
        let mysql_sealed = sealer
            .seal(r#"{"mysql_password":"MY_DB_SECRET_PASSWORD"}"#)
            .unwrap();
        store
            .insert_job(
                "MySQL备份",
                true,
                "mysql",
                dest_id,
                "/115open/backup/mysql",
                Some("0 4 * * *"),
                Some(5),
                r#"{"mode":"dump","host":"127.0.0.1","port":3306,"user":"root"}"#,
                Some(&mysql_sealed),
            )
            .unwrap();

        let fake = FakeDest::new();
        let out = sync_to_destination(&store, &fake, dest_id, false)
            .await
            .unwrap();
        let rec1 = out.record.clone();
        assert!(out.uploaded);
        assert_eq!(
            rec1.remote_path,
            "/115open/quantumark/config/quantumark-manifest.json"
        );
        assert_eq!(fake.upload_count(), 1);

        // 校验云端文件内容绝不含任何凭据明文或密文
        let raw = String::from_utf8(fake.content(&rec1.remote_path).unwrap()).unwrap();
        assert!(!raw.contains("SUPER_SECRET_TOKEN_XYZ"));
        assert!(!raw.contains("MY_DB_SECRET_PASSWORD"));
        assert!(!raw.contains(&secret_sealed));
        assert!(!raw.contains(&mysql_sealed));

        // 未变动时 force=false 不重复上传
        let out2 = sync_to_destination(&store, &fake, dest_id, false)
            .await
            .unwrap();
        assert!(!out2.uploaded);
        assert_eq!(fake.upload_count(), 1);

        // 读回清单
        let fetched = fetch_manifest(&fake, "/115open").await.unwrap().unwrap();
        assert_eq!(fetched.jobs.len(), 1);
        assert_eq!(fetched.jobs[0].name, "MySQL备份");
        assert!(fetched.jobs[0].has_mysql_password);
    }

    #[tokio::test]
    async fn 本地没有同步记录但云端已有旧清单时也要覆盖成功() {
        let (_dir, store) = temp_store();
        let dest_id = store
            .insert_destination(
                "cd2",
                "clouddrive2",
                r#"{"address":"http://192.168.8.114:19798","root":"/115open"}"#,
                None,
            )
            .unwrap();
        let fake = FakeDest::new();
        // 旧机器（或灾前）留在云端的清单；新实例的数据库里没有它的同步记录
        fake.put(
            "/115open/_quantumark/manifest.json",
            br#"{"schema_version":1,"jobs":"STALE"}"#,
        );

        let out = sync_to_destination(&store, &fake, dest_id, false)
            .await
            .unwrap();
        let rec = out.record.clone();
        assert!(out.uploaded);
        let raw = String::from_utf8(fake.content(&rec.remote_path).unwrap()).unwrap();
        assert!(!raw.contains("STALE"), "云端必须换成新清单: {raw}");
        assert!(raw.contains("schema_version"));
        assert!(
            !fake.exists("/115open/_quantumark/manifest.json.bmpart"),
            "不能把临时文件留在云端"
        );
    }

    #[test]
    fn 还原清单幂等且新任务强制停用() {
        let (_dir, store) = temp_store();
        let sealer = Sealer::from_key([5u8; 32]);
        let manifest = Manifest {
            schema_version: 1,
            app_version: "0.1.7".into(),
            updated_at: now(),
            destination: ManifestDest {
                name: "my-cd2".into(),
                kind: "clouddrive2".into(),
                address: "http://192.168.8.114:19798".into(),
                root: "/115open".into(),
            },
            policy: Policy {
                file_gap_ms: 500,
                ..Policy::default()
            },
            jobs: vec![ManifestJob {
                name: "照片镜像".into(),
                enabled: true,
                kind: "mirror".into(),
                remote_dir: "/115open/photos".into(),
                cron: Some("0 3 * * *".into()),
                keep: None,
                options: serde_json::json!({"source": "/host/photos"}),
                has_mysql_password: false,
            }],
        };

        let secret = DestSecret::Token {
            token: "new-token-1234".into(),
        };
        let r1 = import_manifest(
            &store,
            &sealer,
            &manifest,
            &ImportOptions {
                address: "http://192.168.8.114:19798",
                root: "/115open",
                secret: &secret,
                only_job_names: None,
                apply_policy: true,
                remap: None,
                new_mysql_password: None,
            },
        )
        .unwrap();
        assert!(r1.destination_created);
        assert_eq!(r1.jobs_created, 1);
        assert_eq!(r1.jobs_skipped, 0);
        assert!(r1.policy_applied);

        let jobs = store.list_jobs().unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(!jobs[0].enabled, "灾后还原的任务必须默认停用定时调度");
        assert_eq!(store.policy().file_gap_ms, 500);

        // 再次导入应当幂等跳过
        let r2 = import_manifest(
            &store,
            &sealer,
            &manifest,
            &ImportOptions {
                address: "http://192.168.8.114:19798",
                root: "/115open",
                secret: &secret,
                only_job_names: None,
                apply_policy: false,
                remap: None,
                new_mysql_password: None,
            },
        )
        .unwrap();
        assert!(!r2.destination_created);
        assert_eq!(r2.destination_id, r1.destination_id);
        assert_eq!(r2.jobs_created, 0);
        assert_eq!(r2.jobs_skipped, 1);
    }

    fn sample_manifest(root: &str) -> Manifest {
        let job = |name: &str, kind: &str, remote_dir: &str, options: Value| ManifestJob {
            name: name.into(),
            enabled: true,
            kind: kind.into(),
            remote_dir: remote_dir.into(),
            cron: None,
            keep: None,
            options,
            has_mysql_password: kind == "mysql",
        };
        Manifest {
            schema_version: 1,
            app_version: "0.1.7".into(),
            updated_at: now(),
            destination: ManifestDest {
                name: "my-cd2".into(),
                kind: "clouddrive2".into(),
                address: "http://192.168.8.114:19798".into(),
                root: root.into(),
            },
            policy: Policy::default(),
            jobs: vec![
                job(
                    "照片",
                    "mirror",
                    "/115open/photos",
                    serde_json::json!({
                        "source": "/host/photos", "sync_delete": false,
                        "delete_local": true, "local_trash": "/restore/photos/.trash",
                    }),
                ),
                job(
                    "文档",
                    "archive",
                    "/115open/docs",
                    serde_json::json!({ "source": "/host/docs" }),
                ),
                job(
                    "数据库",
                    "mysql",
                    "/115open/mysql",
                    serde_json::json!({
                        "mode": "dump", "host": "192.168.8.139", "port": 3306, "user": "old_user",
                    }),
                ),
                job(
                    "数据目录",
                    "mysql",
                    "/115open/datadir",
                    serde_json::json!({
                        "mode": "mirror", "source": "/host/var/lib/mysql",
                    }),
                ),
            ],
        }
    }

    fn options_of(store: &Store, name: &str) -> Value {
        let job = store.job_by_name(name).unwrap().unwrap();
        serde_json::from_str(&job.options_json).unwrap()
    }

    #[test]
    fn 换机迁移改写源目录与数据库地址并保存密码() {
        let (_dir, store) = temp_store();
        let sealer = Sealer::from_key([5u8; 32]);
        let secret = DestSecret::Token {
            token: "tok".into(),
        };
        let remap = ImportRemap {
            sources: vec![
                JobSourceRemap {
                    name: "照片".into(),
                    source: "/restore/photos/".into(),
                },
                JobSourceRemap {
                    name: "文档".into(),
                    source: "/restore/x/docs".into(),
                },
                JobSourceRemap {
                    name: "数据目录".into(),
                    source: "/restore/var/lib/mysql".into(),
                },
                // 连库导出的任务没有源目录，这一条应被忽略
                JobSourceRemap {
                    name: "数据库".into(),
                    source: "/should/be/ignored".into(),
                },
            ],
            mysql_host: Some("10.0.0.2".into()),
            mysql_port: Some(3307),
            mysql_user: Some("new_user".into()),
            save_mysql_password: true,
        };

        let r = import_manifest(
            &store,
            &sealer,
            &sample_manifest("/115open"),
            &ImportOptions {
                address: "http://192.168.8.114:19798",
                root: "/115open",
                secret: &secret,
                only_job_names: None,
                apply_policy: false,
                remap: Some(&remap),
                new_mysql_password: Some("NEW_DB_PASSWORD"),
            },
        )
        .unwrap();

        assert_eq!(r.jobs_created, 4);
        assert_eq!(r.remapped_jobs, 4);
        assert!(r.mysql_password_saved);

        let photos = options_of(&store, "照片");
        assert_eq!(photos["source"], "/restore/photos");
        // 回收目录落进了新源目录，必须清掉
        assert!(photos["local_trash"].is_null());
        assert_eq!(photos["delete_local"], true);
        assert_eq!(options_of(&store, "文档")["source"], "/restore/x/docs");
        assert_eq!(
            options_of(&store, "数据目录")["source"],
            "/restore/var/lib/mysql"
        );

        let db = options_of(&store, "数据库");
        assert_eq!(db["host"], "10.0.0.2");
        assert_eq!(db["port"], 3307);
        assert_eq!(db["user"], "new_user");
        assert!(db.get("source").is_none() || db["source"].is_null());

        // 数据库密码加密保存，明文不落库
        let job = store.job_by_name("数据库").unwrap().unwrap();
        let sealed = job.secret_sealed.expect("连库导出任务应保存数据库密码");
        assert!(!sealed.contains("NEW_DB_PASSWORD"));
        let plain = sealer.open(&sealed).unwrap();
        assert!(plain.contains("NEW_DB_PASSWORD"));

        // 需要确认的事项：源目录 + 缺密码
        let names: Vec<_> = r.attention.iter().map(|a| a.job_name.as_str()).collect();
        assert_eq!(names, vec!["照片", "文档", "数据库", "数据目录"]);
        assert!(r.attention.iter().all(|a| !a.missing_mysql_password));
    }

    #[test]
    fn 不保存密码时连库任务标记需要补填() {
        let (_dir, store) = temp_store();
        let sealer = Sealer::from_key([5u8; 32]);
        let secret = DestSecret::Token {
            token: "tok".into(),
        };
        let r = import_manifest(
            &store,
            &sealer,
            &sample_manifest("/115open"),
            &ImportOptions {
                address: "http://192.168.8.114:19798",
                root: "/115open",
                secret: &secret,
                only_job_names: Some(&["数据库".to_string()]),
                apply_policy: false,
                remap: None,
                new_mysql_password: None,
            },
        )
        .unwrap();
        assert_eq!(r.jobs_created, 1);
        assert_eq!(r.remapped_jobs, 0);
        assert!(!r.mysql_password_saved);
        assert_eq!(r.attention.len(), 1);
        assert!(r.attention[0].missing_mysql_password);
        assert!(r.attention[0].source.is_none());
        assert!(
            store
                .job_by_name("数据库")
                .unwrap()
                .unwrap()
                .secret_sealed
                .is_none()
        );
    }

    #[test]
    fn 根路径不同时远端目录跟着换前缀() {
        assert_eq!(
            remap_remote_dir("/115open/a/b", "/115open", "/115"),
            "/115/a/b"
        );
        assert_eq!(remap_remote_dir("/115open", "/115open", "/115"), "/115");
        // 前缀只是长得像（/115open 是 /115o 的延伸），不能误改
        assert_eq!(
            remap_remote_dir("/115openx/a", "/115open", "/115"),
            "/115openx/a"
        );
        assert_eq!(remap_remote_dir("/other/a", "/115open", "/115"), "/other/a");
        assert_eq!(
            remap_remote_dir("/115open/a/", "/115open", "/115open"),
            "/115open/a/"
        );

        let (_dir, store) = temp_store();
        let sealer = Sealer::from_key([5u8; 32]);
        let secret = DestSecret::Token {
            token: "tok".into(),
        };
        import_manifest(
            &store,
            &sealer,
            &sample_manifest("/115open"),
            &ImportOptions {
                address: "http://192.168.8.114:19798",
                root: "/115/",
                secret: &secret,
                only_job_names: Some(&["照片".to_string()]),
                apply_policy: false,
                remap: None,
                new_mysql_password: None,
            },
        )
        .unwrap();
        let job = store.job_by_name("照片").unwrap().unwrap();
        assert_eq!(job.remote_dir, "/115/photos");
    }

    #[test]
    fn 非法的迁移设置要报错且什么都不导入() {
        let (_dir, store) = temp_store();
        let sealer = Sealer::from_key([5u8; 32]);
        let secret = DestSecret::Token {
            token: "tok".into(),
        };
        for bad in [
            ImportRemap {
                sources: vec![JobSourceRemap {
                    name: "照片".into(),
                    source: "restore/photos".into(),
                }],
                ..Default::default()
            },
            ImportRemap {
                sources: vec![JobSourceRemap {
                    name: "照片".into(),
                    source: " ".into(),
                }],
                ..Default::default()
            },
            ImportRemap {
                mysql_host: Some("  ".into()),
                ..Default::default()
            },
        ] {
            let r = import_manifest(
                &store,
                &sealer,
                &sample_manifest("/115open"),
                &ImportOptions {
                    address: "http://192.168.8.114:19798",
                    root: "/115open",
                    secret: &secret,
                    only_job_names: None,
                    apply_policy: false,
                    remap: Some(&bad),
                    new_mysql_password: None,
                },
            );
            assert!(r.is_err(), "应当拒绝: {bad:?}");
        }
        assert!(store.list_jobs().unwrap().is_empty());
        assert!(store.list_destinations().unwrap().is_empty());
    }
    #[tokio::test]
    async fn 新路径同步在根路径备份目录下且发现零列目录() {
        let (_dir, store) = temp_store();
        let dest_id = store
            .insert_destination(
                "cd2",
                "clouddrive2",
                r#"{"address":"http://192.168.8.114:19798","root":"/115open/backup"}"#,
                None,
            )
            .unwrap();
        let fake = FakeDest::new();
        // 模拟 CD2：父目录不存在时上传先返回 NotFound，由 ensure_dir 回退建目录
        fake.require_parent_dir
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let out = sync_to_destination(&store, &fake, dest_id, false)
            .await
            .unwrap();
        assert!(out.uploaded);
        assert_eq!(
            out.record.remote_path,
            "/115open/backup/quantumark/config/quantumark-manifest.json"
        );
        assert!(fake.exists(&out.record.remote_path));
        assert!(fake.ensure_dir_calls.load(std::sync::atomic::Ordering::Relaxed) >= 1);
        assert!(!fake.exists("/115open/backup/quantumark/config/quantumark-manifest.json.bmpart"));

        // 发现：只 stat/读，不列目录
        let listing_before = fake.list_count();
        let lookup = discover_manifest(&fake, "/115open/backup").await.unwrap();
        assert_eq!(lookup.source, "default");
        assert_eq!(lookup.path, "/115open/backup/quantumark/config/quantumark-manifest.json");
        assert!(lookup.manifest.is_some());
        assert_eq!(fake.list_count(), listing_before);

        // 再次同步：目录已存在，不调用 ensure_dir 且跳过上传
        let enc_before = fake.ensure_dir_calls.load(std::sync::atomic::Ordering::Relaxed);
        let up_before = fake.upload_count();
        let out2 = sync_to_destination(&store, &fake, dest_id, false)
            .await
            .unwrap();
        assert!(!out2.uploaded);
        assert_eq!(fake.upload_count(), up_before);
        assert_eq!(fake.ensure_dir_calls.load(std::sync::atomic::Ordering::Relaxed), enc_before);
    }

    #[tokio::test]
    async fn 云端清单被误删后下次同步会重建() {
        let (_dir, store) = temp_store();
        let dest_id = store
            .insert_destination(
                "cd2",
                "clouddrive2",
                r#"{"address":"http://192.168.8.114:19798","root":"/115open/backup"}"#,
                None,
            )
            .unwrap();
        let fake = FakeDest::new();
        let out = sync_to_destination(&store, &fake, dest_id, false)
            .await
            .unwrap();
        assert!(out.uploaded);
        let path = out.record.remote_path.clone();
        fake.delete(&path).await.unwrap();
        assert!(!fake.exists(&path));
        let out2 = sync_to_destination(&store, &fake, dest_id, false)
            .await
            .unwrap();
        assert!(out2.uploaded, "云端文件被删，指纹/路径未变也必须重传");
        assert!(fake.exists(&path));
        // 手动同步(force) 始终重传
        let out3 = sync_to_destination(&store, &fake, dest_id, true)
            .await
            .unwrap();
        assert!(out3.uploaded);
    }

    #[tokio::test]
    async fn 旧路径回退与损坏新路径不回退() {
        let (_dir, store) = temp_store();
        let dest_id = store
            .insert_destination(
                "cd2",
                "clouddrive2",
                r#"{"address":"http://192.168.8.114:19798","root":"/115open/backup"}"#,
                None,
            )
            .unwrap();
        let fake = FakeDest::new();
        let out = sync_to_destination(&store, &fake, dest_id, false)
            .await
            .unwrap();
        let good = fake.content(&out.record.remote_path).unwrap();

        // 只有旧路径有清单：命中并标 legacy
        let fake2 = FakeDest::new();
        fake2.put("/115open/backup/_quantumark/manifest.json", &good);
        let lookup = discover_manifest(&fake2, "/115open/backup").await.unwrap();
        assert_eq!(lookup.source, "legacy");
        assert!(lookup.legacy_hit);
        assert!(lookup.manifest.is_some());
        assert!(lookup.checked.contains(&"/115open/backup/quantumark/config/quantumark-manifest.json".to_string()));

        // 新路径存在但损坏：直接报错，不回退旧路径
        let fake3 = FakeDest::new();
        fake3.put("/115open/backup/quantumark/config/quantumark-manifest.json", b"not-json");
        fake3.put("/115open/backup/_quantumark/manifest.json", &good);
        let lookup = discover_manifest(&fake3, "/115open/backup").await.unwrap();
        assert!(lookup.manifest.is_none());
        assert!(lookup.error.is_some());
        assert_eq!(lookup.source, "none");
    }

    #[tokio::test]
    async fn 迁移清理旧文件且手动同步才清理空旧目录() {
        let (_dir, store) = temp_store();
        let dest_id = store
            .insert_destination(
                "cd2",
                "clouddrive2",
                r#"{"address":"http://192.168.8.114:19798","root":"/115open/backup"}"#,
                None,
            )
            .unwrap();
        let fake = FakeDest::new();
        // 旧版本留下的清单 + 用户在旧目录里的其它文件
        let legacy_ok = serde_json::to_vec_pretty(&build_manifest(&store, dest_id).unwrap()).unwrap();
        fake.put("/115open/backup/_quantumark/manifest.json", &legacy_ok);
        fake.put("/115open/backup/_quantumark/other.txt", b"keep");

        // 自动同步：写新路径成功 → 删旧清单文件；非空旧目录保留并告警
        let out = sync_to_destination(&store, &fake, dest_id, false)
            .await
            .unwrap();
        assert!(out.uploaded);
        assert!(!fake.exists("/115open/backup/_quantumark/manifest.json"));
        assert!(fake.exists("/115open/backup/_quantumark/other.txt"));
        assert!(fake.exists("/115open/backup/_quantumark"), "非空目录不应删除");
        let hint = out.record.cleanup_hint.unwrap_or_default();
        assert!(hint.contains("quantumark"), "应提示旧目录待手工处理: {hint}");

        // 空旧目录：手动同步(force) 且旧目录在当前 root 内才删
        let fake_empty = FakeDest::new();
        fake_empty.put("/115open/backup/_quantumark/manifest.json", &legacy_ok);
        let out2 = sync_to_destination(&store, &fake_empty, dest_id, true)
            .await
            .unwrap();
        assert!(out2.uploaded);
        assert!(!fake_empty.exists("/115open/backup/_quantumark/manifest.json"));
        assert!(
            !fake_empty.exists("/115open/backup/_quantumark"),
            "空旧目录应被清理"
        );

        // 旧文件不可解析：不自动删除，只提示手工删除
        let fake_bad = FakeDest::new();
        fake_bad.put("/115open/backup/_quantumark/manifest.json", b"not-a-manifest");
        let out3 = sync_to_destination(&store, &fake_bad, dest_id, false)
            .await
            .unwrap();
        assert!(out3.uploaded);
        assert!(fake_bad.exists("/115open/backup/_quantumark/manifest.json"));
        let hint3 = out3.record.cleanup_hint.unwrap_or_default();
        assert!(hint3.contains("/115open/backup/_quantumark/manifest.json"), "{hint3}");
    }

    #[test]
    fn 保留目录判断与边界() {
        assert!(is_reserved_path("/115open/backup", "/115open/backup/quantumark"));
        assert!(is_reserved_path("/115open/backup", "/115open/backup/quantumark/config/x.json"));
        assert!(!is_reserved_path("/115open/backup", "/115open/backup/quantumark2"));
        assert!(!is_reserved_path("/115open/backup", "/115open/backup/media/quantumark"));
        assert!(covers_reserved_subtree("/115open/backup", "/115open/backup"));
        assert!(!covers_reserved_subtree("/115open/backup", "/115open/backup/media"));
    }

    #[test]
    fn 换机映射保护不重复拼前缀() {
        // new_root 是 old_root 后代：/115open/backup 已在 new_root 下，原样保留
        assert_eq!(
            remap_remote_dir("/115open/backup", "/115open", "/115open/backup"),
            "/115open/backup"
        );
        assert_eq!(
            remap_remote_dir("/115open/backup/media", "/115open", "/115open/backup"),
            "/115open/backup/media"
        );
        // 不在 new_root 下的旧任务保持原值（不被改写成 /115open/backup/other）
        assert_eq!(
            remap_remote_dir("/115open/other", "/115open", "/115open/backup"),
            "/115open/other"
        );
        // 常规 /115open → /115 仍正常替换
        assert_eq!(
            remap_remote_dir("/115open/backup/media", "/115open", "/115"),
            "/115/backup/media"
        );
    }
}
