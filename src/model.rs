// 数据模型：任务、目的地、运行记录、限速策略。
//
// 落库时用 *_row 结构（secret 是密文）；对外返回时用不带 secret 的结构。

use serde::{Deserialize, Serialize};

/// 任务类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    /// 目录镜像：增量上传，可选同步删除。
    Mirror,
    /// 目录归档：每次运行打一个包。
    Archive,
    /// MySQL / MariaDB 逻辑转储。
    Mysql,
}

impl JobKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobKind::Mirror => "mirror",
            JobKind::Archive => "archive",
            JobKind::Mysql => "mysql",
        }
    }

    pub fn parse(s: &str) -> Result<JobKind, String> {
        match s {
            "mirror" => Ok(JobKind::Mirror),
            "archive" => Ok(JobKind::Archive),
            "mysql" => Ok(JobKind::Mysql),
            other => Err(format!("未知的任务类型: {other}")),
        }
    }
}

/// 目的地配置（不含凭据）。首版只有 CD2，type 固定 clouddrive2。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DestConfig {
    /// CD2 的地址，如 http://192.168.8.114:19798
    pub address: String,
    /// 115 在 CD2 里的根路径，如 /115open
    pub root: String,
}

/// 目的地凭据。加密后存库，永不回显。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DestSecret {
    /// 推荐：CD2 网页里创建的 API Token。
    Token { token: String },
    /// 兜底：CD2 账号密码（每次 GetToken 换 JWT）。
    Password { user: String, password: String },
}

impl DestSecret {
    /// 打码后的展示用文本。
    pub fn masked(&self) -> String {
        match self {
            DestSecret::Token { token } => format!("Token 已设置 ({})", tail(token)),
            DestSecret::Password { user, .. } => format!("账号密码已设置 ({user})"),
        }
    }
}

fn tail(s: &str) -> String {
    let n = s.chars().count();
    if n <= 4 {
        "****".to_string()
    } else {
        let t: String = s.chars().skip(n - 4).collect();
        format!("****{t}")
    }
}

/// 目的地行（含密文）。
#[derive(Clone, Debug)]
pub struct DestinationRow {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub config_json: String,
    pub secret_sealed: Option<String>,
    /// 留给后续界面展示
    #[allow(dead_code)]
    pub created_at: i64,
    #[allow(dead_code)]
    pub updated_at: i64,
}

impl DestinationRow {
    pub fn config(&self) -> Result<DestConfig, String> {
        serde_json::from_str(&self.config_json).map_err(|e| format!("目的地配置损坏: {e}"))
    }
}

/// 镜像任务参数。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MirrorOptions {
    /// 容器内的源目录，如 /mnt/source/media
    pub source: String,
    /// 包含规则（为空表示全部）
    #[serde(default)]
    pub include: Vec<String>,
    /// 排除规则（glob，按相对路径和文件名匹配）
    #[serde(default = "default_excludes")]
    pub exclude: Vec<String>,
    /// 源端删除后是否同步删除云端（默认关）
    #[serde(default)]
    pub sync_delete: bool,
    /// 跳过首次认领（强制重传，调试用）
    #[serde(default)]
    pub skip_adopt: bool,
    /// 上传校验通过后删除本地文件（本地不留存）
    #[serde(default)]
    pub delete_local: bool,
    /// 删本地时先移到这个目录（留空 = 直接删除）。必须在源目录之外。
    #[serde(default)]
    pub local_trash: Option<String>,
    /// 多设备入站（投递队列）模式；`None` = 普通镜像，行为与旧版本完全一致。
    #[serde(default)]
    pub inbound: Option<InboundOptions>,
}

/// 多设备入站参数。开启后这个镜像任务被当作「投递队列」：
/// 首段目录名是设备名，上传成功后删本地，删除请求先落库再执行。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InboundOptions {
    /// 同一个文件连续失败多少轮就隔离（跳过，直到内容变化或人工放行）
    #[serde(default = "d3")]
    pub isolate_after: u32,
    /// 单轮上传字节预算；0 = 不限
    #[serde(default)]
    pub budget_bytes: u64,
    /// 本地空闲空间低于此值时进入「受压」：取消预算上限、减小批量
    #[serde(default = "d_reserve")]
    pub reserve_bytes: u64,
    /// 受压时单批写入文件数（替代 policy.upload_batch）
    #[serde(default = "d_pressure_batch")]
    pub pressure_batch: u64,
}

fn d_reserve() -> u64 {
    5 * 1024 * 1024 * 1024
}

fn d_pressure_batch() -> u64 {
    8
}

impl InboundOptions {
    /// 连续失败达到多少次进隔离（至少 1，防止配成 0 后立刻隔离一切）。
    pub fn isolate_threshold(&self) -> u32 {
        self.isolate_after.max(1)
    }

    /// 入站页保存与队列任务构造共用的范围校验。
    pub fn validate(&self) -> Result<(), String> {
        if self.isolate_after == 0 || self.isolate_after > 20 {
            return Err("隔离阈值要在 1–20 之间".into());
        }
        if self.pressure_batch == 0 || self.pressure_batch > 512 {
            return Err("受压时的批量要在 1–512 之间".into());
        }
        Ok(())
    }
}

impl Default for InboundOptions {
    fn default() -> Self {
        InboundOptions {
            isolate_after: 3,
            budget_bytes: 0,
            reserve_bytes: d_reserve(),
            pressure_batch: d_pressure_batch(),
        }
    }
}

/// 全局入站源：所有「多设备入站」队列共享的投递目录与默认参数。
///
/// 存在 `settings` 表（键 `inbound_source`），不建表不加列。它只是**新建队列时的
/// 默认值**：队列把当时的路径与参数拷进自己的 `options`，执行期只读任务自身配置。
/// 这样改全局默认值不会把正在跑的队列指到别处，也能安全地删掉这个设置。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InboundSource {
    /// 容器内的投递目录（必须可写，例如 /upload）
    pub path: String,
    /// 队列没单独指定时用它
    #[serde(default)]
    pub defaults: InboundOptions,
}

impl InboundSource {
    pub const SETTING_KEY: &'static str = "inbound_source";
}

pub fn default_excludes() -> Vec<String> {
    [
        "@eaDir",
        "#recycle",
        ".DS_Store",
        "Thumbs.db",
        "._*",
        "*.tmp",
        "*.part",
        "*.bmpart",
        "*.qmpart",
        "qm_push.py",
        "qm_push.ps1",
        "qm_push.command",
        "qm_push.cmd",
        ".qm-delete",
        ".stfolder",
        ".Trash*",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// 归档任务参数。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveOptions {
    pub source: String,
    #[serde(default)]
    pub exclude: Vec<String>,
    /// zstd 压缩级别 1-19，默认 3
    #[serde(default = "default_zstd_level")]
    pub zstd_level: i32,
    /// age 公钥（age1...），为空表示不加密
    #[serde(default)]
    pub age_recipient: Option<String>,
}

/// MySQL / MariaDB 备份参数。
///
/// 三种方式：
///   - dump    ：连数据库做逻辑转储（默认，一致性最好，不需要停库）
///   - archive ：把数据目录打成一个包（文件级，建议停库或快照）
///   - mirror  ：按文件增量同步数据目录（文件级）
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MysqlOptions {
    /// dump / archive / mirror
    #[serde(default = "default_mysql_mode")]
    pub mode: String,
    // ---- dump 方式 ----
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_mysql_port")]
    pub port: u16,
    #[serde(default)]
    pub user: String,
    /// 空表示所有非系统库
    #[serde(default)]
    pub databases: Vec<String>,
    /// 追加给 mariadb-dump 的参数
    #[serde(default)]
    pub extra_args: Vec<String>,
    // ---- archive / mirror 方式 ----
    /// 数据目录（容器内路径，如 /host/var/lib/mysql）
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub exclude: Vec<String>,
    // ---- 通用 ----
    #[serde(default = "default_zstd_level")]
    pub zstd_level: i32,
    #[serde(default)]
    pub age_recipient: Option<String>,
}

/// 任务的敏感附加信息（目前只有数据库密码）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct JobSecret {
    #[serde(default)]
    pub mysql_password: Option<String>,
}

pub fn default_mysql_mode() -> String {
    "dump".to_string()
}

fn default_mysql_port() -> u16 {
    3306
}

fn default_zstd_level() -> i32 {
    3
}

/// 任务行。
#[derive(Clone, Debug)]
pub struct JobRow {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
    pub kind: String,
    pub destination_id: i64,
    pub remote_dir: String,
    pub cron: Option<String>,
    pub keep: Option<i64>,
    pub options_json: String,
    pub secret_sealed: Option<String>,
    /// 留给后续界面展示
    #[allow(dead_code)]
    pub created_at: i64,
    #[allow(dead_code)]
    pub updated_at: i64,
}

impl JobRow {
    pub fn kind(&self) -> Result<JobKind, String> {
        JobKind::parse(&self.kind)
    }
}

/// 运行统计。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RunStats {
    /// 本轮经过过滤、认领和预算后的计划上传量。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_initial_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_initial_files: Option<u64>,
    /// 本轮 MySQL 逻辑导出前各库的数据与索引估算字节数。
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub mysql_sizes: std::collections::BTreeMap<String, u64>,
    /// 本轮逻辑导出成功的各库压缩包大小（旧运行记录只有上传总量）。
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub mysql_uploaded: std::collections::BTreeMap<String, u64>,
    /// 本机镜像的完整扫描字节数，或目录归档压缩前的 tar 字节数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_bytes: Option<u64>,
    /// 源端扫描到的文件数
    pub scanned: u64,
    /// 需要处理的文件数
    pub candidates: u64,
    /// 实际写入（上传）成功数
    pub uploaded: u64,
    pub uploaded_bytes: u64,
    /// 已存在、按校验认领数
    pub adopted: u64,
    /// 跳过（未变化）
    pub skipped: u64,
    /// 删除云端旧文件数
    pub deleted: u64,
    /// 失败文件数
    pub failed: u64,
    /// 上传后清理掉的本地文件数
    #[serde(default)]
    pub local_deleted: u64,
    /// 上传途中被发现已变化、回滚临时名留到下一轮的个数（不算失败）
    #[serde(default)]
    pub deferred: u64,
    /// 因连续失败被隔离而跳过的个数
    #[serde(default)]
    pub quarantined: u64,
    #[serde(default)]
    pub scan_at: Option<i64>,
    #[serde(default)]
    pub scan_incomplete: bool,
    #[serde(default)]
    pub free_bytes: Option<u64>,
    /// 扫描时的待处理总量，包含静置和隔离文件。
    #[serde(default)]
    pub initial_backlog: u64,
    #[serde(default)]
    pub settling: u64,
    /// 本轮待处理总量扣除已提交文件，未包含扫描后的新投递。
    #[serde(default)]
    pub backlog_files: u64,
    #[serde(default)]
    pub backlog_bytes: u64,
    /// 磁盘余量低于保留值、本轮按受压策略执行
    #[serde(default)]
    pub pressure: bool,
}

impl RunStats {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// 运行记录行。
#[derive(Clone, Debug)]
pub struct RunRow {
    pub id: i64,
    pub job_id: i64,
    pub trigger: String,
    pub status: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub stats_json: Option<String>,
    pub error: Option<String>,
    pub log_path: Option<String>,
}

/// 灾难恢复运行统计。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RestoreStats {
    /// 计划恢复的总项数（含配置还原、各任务/库项）
    pub items_total: u64,
    /// 已完成的项数
    pub items_done: u64,
    /// 实际下载/还原的文件数（镜像按文件计、归档按包计、MySQL 按库计）
    pub files_restored: u64,
    /// 下载/处理的总字节数
    pub bytes_restored: u64,
    /// 跳过的已有同大小文件数
    pub skipped: u64,
    /// 失败数（文件或单项）
    pub failed: u64,
    /// 还原的配置任务数
    pub jobs_imported: u64,
    /// 回填到备份任务索引的文件数（之后首次备份不必再做云端认领）
    #[serde(default)]
    pub files_indexed: u64,
    /// 本次恢复实际创建的任务 ID 列表（「核对后一键启用」只作用于这些任务）
    #[serde(default)]
    pub imported_job_ids: Vec<i64>,
    /// 导入任务时的待确认项（缺密码、远端目录不在新根路径下等）
    #[serde(default)]
    pub attention: Vec<RestoreAttention>,
}

/// 恢复导入任务的待确认项（脱敏：不含凭据，仅位置与原因）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RestoreAttention {
    pub job_id: i64,
    pub job_name: String,
    pub source: Option<String>,
    pub missing_mysql_password: bool,
    pub remote_dir_outside_root: bool,
    pub remote_dir: String,
    pub mysql_host: Option<String>,
    pub mysql_port: Option<u16>,
    pub mysql_user: Option<String>,
    pub reasons: Vec<String>,
}

impl RestoreStats {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// 恢复记录行（只存脱敏摘要，绝不含任何令牌/密码/私钥）。
#[derive(Clone, Debug)]
pub struct RestoreRow {
    pub id: i64,
    pub status: String,
    pub summary_json: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub stats_json: Option<String>,
    pub error: Option<String>,
    pub log_path: Option<String>,
}

/// 文件索引行。
#[derive(Clone, Debug)]
pub struct FileRow {
    pub job_id: i64,
    pub rel: String,
    pub size: i64,
    pub mtime_ns: i64,
    pub sha1: Option<String>,
    pub remote_path: String,
    pub updated_at: i64,
}

/// 回执只接收设备内的相对路径和文件版本，不记录客户端源目录。
#[derive(Deserialize)]
pub struct ReceiptFile {
    pub rel: String,
    pub size: i64,
    pub mtime_ns: i64,
}

/// 入站设备（`rel` 首段），只用于展示与审计。
#[derive(Clone, Debug, Serialize)]
pub struct InboundDeviceRow {
    pub job_id: i64,
    pub name: String,
    pub note: Option<String>,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub receipts_enabled: bool,
    pub source_bytes: Option<i64>,
    pub source_files: Option<i64>,
    pub source_at_ns: Option<i64>,
    /// 是否已确认（只有确认过的设备才能凭 `.qm-delete` 删云端文件）
    pub trusted: bool,
}

/// 单文件失败记录（隔离状态）。
#[derive(Clone, Debug, Serialize)]
pub struct InboundFailureRow {
    pub job_id: i64,
    pub rel: String,
    pub attempts: u32,
    pub quarantined: bool,
    pub last_size: i64,
    pub last_mtime_ns: i64,
    pub last_run_id: Option<i64>,
    pub first_failed_at: i64,
    pub last_failed_at: i64,
    pub last_error: Option<String>,
}

/// 删除账本的一行：请求与审计合一，终态行保留不清。
#[derive(Clone, Debug, Serialize)]
pub struct InboundTombstoneRow {
    pub id: i64,
    pub job_id: i64,
    pub rel: String,
    pub device: Option<String>,
    pub marker_path: String,
    /// `marker`（客户端写了 .qm-delete）或 `local_absent`（本地已不存在的清理）
    pub source: String,
    /// `pending` / `pending_confirm` / `deleted` / `failed` / `skipped` / `rejected`
    pub status: String,
    pub reason: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 删除账本的状态取值。
pub mod tombstone_status {
    pub const PENDING: &str = "pending";
    pub const PENDING_CONFIRM: &str = "pending_confirm";
    pub const DELETED: &str = "deleted";
    pub const FAILED: &str = "failed";
    pub const SKIPPED: &str = "skipped";
    pub const REJECTED: &str = "rejected";
}

/// 从相对路径推出设备名（首段）。没有子目录的根文件返回 `None`。
pub fn device_of(rel: &str) -> Option<&str> {
    rel.split_once('/').map(|(d, _)| d)
}

/// 待清理的临时上传（失败中断的 .bmpart）。
#[derive(Clone, Debug)]
pub struct PendingRow {
    pub id: i64,
    #[allow(dead_code)]
    pub job_id: i64,
    pub remote_temp_path: String,
    #[allow(dead_code)]
    pub created_at: i64,
}

/// 已上传的归档（用于保留份数）。
#[derive(Clone, Debug)]
pub struct ArchiveRow {
    pub id: i64,
    #[allow(dead_code)]
    pub job_id: i64,
    pub remote_path: String,
    #[allow(dead_code)]
    pub size: i64,
    #[allow(dead_code)]
    pub sha1: Option<String>,
    #[allow(dead_code)]
    pub created_at: i64,
}

/// 限速与风控策略，可在网页里改。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Policy {
    /// 两个文件之间的最小间隔（毫秒）
    #[serde(default = "d300")]
    pub file_gap_ms: u64,
    /// 两次列目录之间的最小间隔（毫秒）
    #[serde(default = "d1000")]
    pub list_gap_ms: u64,
    /// 两次删除之间的最小间隔（毫秒）
    #[serde(default = "d1000")]
    pub delete_gap_ms: u64,
    /// 任意两次 CD2 调用之间的最小间隔（毫秒）
    #[serde(default = "d50")]
    pub rpc_gap_ms: u64,
    /// 上传状态轮询间隔（毫秒）
    #[serde(default = "d10000")]
    pub poll_ms: u64,
    /// 连续失败多少次中止本轮
    #[serde(default = "d3")]
    pub max_failures: u32,
    /// 触发风控后的冷却时间（分钟）
    #[serde(default = "d60")]
    pub cooldown_minutes: u64,
    /// 上传时是否要求 CD2 立刻上传（不排队）
    #[serde(default = "dtrue")]
    pub upload_immediately: bool,
    /// 停机错过的定时任务，多久以内补跑（秒）
    #[serde(default = "d86400")]
    pub misfire_window_s: u64,
    /// 一批同时写入（写到临时名、还在 CD2 队列里等着传）的文件数
    #[serde(default = "d128")]
    pub upload_batch: u64,
    /// 同时在途的 CD2 调用数（1 = 完全串行，命中风控时用它退回）
    #[serde(default = "d4")]
    pub rpc_concurrency: u64,
    /// 单个文件写入 CD2 的超时（分钟）。大文件按 115 的实际上行速度可能要传很久，
    /// 太短会在写到一半时被掐断（旧值固定 120 秒）。
    #[serde(default = "d360")]
    pub upload_timeout_minutes: u64,
}

fn d50() -> u64 {
    50
}
fn d300() -> u64 {
    300
}
fn d1000() -> u64 {
    1000
}
fn d10000() -> u64 {
    10000
}
fn d3() -> u32 {
    3
}
fn d60() -> u64 {
    60
}
fn d86400() -> u64 {
    86400
}
fn dtrue() -> bool {
    true
}
fn d128() -> u64 {
    128
}
fn d4() -> u64 {
    4
}
/// 单个文件写入的超时（分钟），默认 6 小时。
fn d360() -> u64 {
    360
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            file_gap_ms: d300(),
            list_gap_ms: d1000(),
            delete_gap_ms: d1000(),
            rpc_gap_ms: d50(),
            poll_ms: d10000(),
            max_failures: d3(),
            cooldown_minutes: d60(),
            upload_immediately: dtrue(),
            misfire_window_s: d86400(),
            upload_batch: d128(),
            rpc_concurrency: d4(),
            upload_timeout_minutes: d360(),
        }
    }
}

impl Policy {
    /// 从设置里读，损坏时回落到默认值。
    pub fn from_json_or_default(raw: Option<&str>) -> Policy {
        raw.and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default()
    }

    /// 单个文件写流的超时。
    ///
    /// 0 或越界一律按默认值处理：老库/外部工具写进 0 时，「夹到 1 分钟」会把
    /// 大文件传不完的老问题原样带回来，安全的回落方向是 360 分钟。
    pub fn upload_timeout(&self) -> std::time::Duration {
        let minutes = match self.upload_timeout_minutes {
            0 => d360(),
            m => m.clamp(1, 1440),
        };
        std::time::Duration::from_secs(minutes * 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 打码只留末尾四位() {
        let s = DestSecret::Token {
            token: "abcdefgh1234".into(),
        };
        let m = s.masked();
        assert!(m.contains("1234"));
        assert!(!m.contains("abcdefgh"));
    }

    #[test]
    fn 短令牌全部打码() {
        let s = DestSecret::Token { token: "ab".into() };
        assert_eq!(s.masked(), "Token 已设置 (****)");
    }

    #[test]
    fn 策略缺字段用默认值() {
        let p = Policy::from_json_or_default(Some(r#"{"poll_ms":5000}"#));
        assert_eq!(p.poll_ms, 5000);
        assert_eq!(p.file_gap_ms, 300);
        assert!(p.upload_immediately);
        // 老库里没有这个字段，必须回落到 6 小时（以前写死 120 秒，大文件传不完）
        assert_eq!(p.upload_timeout_minutes, 360);
    }

    #[test]
    fn 上传超时越界回落默认值() {
        use std::time::Duration;
        let mut p = Policy::default();
        assert_eq!(p.upload_timeout(), Duration::from_secs(360 * 60));
        // 0 是「没配」，不是「1 分钟」；夹到 1 分钟会把大文件传不完的老问题带回来
        p.upload_timeout_minutes = 0;
        assert_eq!(p.upload_timeout(), Duration::from_secs(360 * 60));
        p.upload_timeout_minutes = 1;
        assert_eq!(p.upload_timeout(), Duration::from_secs(60));
        p.upload_timeout_minutes = 1440;
        assert_eq!(p.upload_timeout(), Duration::from_secs(1440 * 60));
        p.upload_timeout_minutes = 99999;
        assert_eq!(p.upload_timeout(), Duration::from_secs(1440 * 60));
    }

    #[test]
    fn 默认排除表非空() {
        assert!(default_excludes().contains(&"@eaDir".to_string()));
    }

    #[test]
    fn 入站参数默认值与校验() {
        let d = InboundOptions::default();
        assert_eq!(d.isolate_after, 3);
        assert_eq!(d.budget_bytes, 0);
        assert_eq!(d.reserve_bytes, 5 * 1024 * 1024 * 1024);
        assert_eq!(d.pressure_batch, 8);
        assert!(d.validate().is_ok());

        // 0 轮隔离等于「立刻隔离一切」，不许
        let bad = InboundOptions {
            isolate_after: 0,
            ..InboundOptions::default()
        };
        assert!(bad.validate().is_err());
        let bad = InboundOptions {
            isolate_after: 21,
            ..InboundOptions::default()
        };
        assert!(bad.validate().is_err());
        let bad = InboundOptions {
            pressure_batch: 0,
            ..InboundOptions::default()
        };
        assert!(bad.validate().is_err());
        let bad = InboundOptions {
            pressure_batch: 513,
            ..InboundOptions::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn 入站源缺省参数走默认值() {
        // 旧版本只存了 path，读回来 defaults 必须能补全
        let s: InboundSource = serde_json::from_str(r#"{"path":"/upload"}"#).unwrap();
        assert_eq!(s.path, "/upload");
        assert_eq!(s.defaults.isolate_after, 3);
        assert_eq!(s.defaults.reserve_bytes, 5 * 1024 * 1024 * 1024);
    }
}
