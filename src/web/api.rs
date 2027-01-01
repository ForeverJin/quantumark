pub mod devices;
pub mod operations;
pub mod preview;
pub mod open;
pub mod transfers;
// JSON 接口实现。

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::auth::{hash_password, verify_password};
use super::{AppState, cookie_value};
use crate::cd2::Cd2Destination;
use crate::destination::Destination;
use crate::jobs::mirror;
use crate::jobs::restore::{
    self, ImportConfigPlan, RestoreItem, RestorePlan, check_dir_writable, detect_local_shortcuts,
    is_archive_filename, is_sql_dump_filename, scan_archive_versions, scan_mysql_dump_versions,
    suggest_target_dir, test_mysql_connection,
};
use crate::manifest::{self, Manifest};
use crate::model::{
    ArchiveOptions, DestConfig, DestSecret, DestinationRow, InboundOptions, InboundSource, JobKind,
    JobSecret, MirrorOptions, MysqlOptions, Policy, RestoreRow, RunRow,
};
use crate::runner::get_cooldown;
use crate::store::now;

// ---------- 错误 ----------

#[derive(Debug)]
pub struct ApiError(String);

impl From<String> for ApiError {
    fn from(value: String) -> Self {
        ApiError(value)
    }
}

impl From<&str> for ApiError {
    fn from(value: &str) -> Self {
        ApiError(value.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, Json(json!({ "error": self.0 }))).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

// ---------- 会话 ----------

fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::fill(&mut buf[..]);
    hex::encode(buf)
}

async fn new_session(
    state: &AppState,
    headers: &HeaderMap,
    hash: &str,
) -> Result<(String, String), ApiError> {
    let token = random_token(32);
    let csrf = random_token(16);
    state
        .store
        .put_session(&token, &csrf, &operations::device(headers), hash)?;
    Ok((token, csrf))
}

fn session_cookie(token: &str) -> String {
    format!("qm_session={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=86400")
}

#[derive(Deserialize)]
pub struct LoginReq {
    password: String,
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<LoginReq>,
) -> ApiResult<Response> {
    let stored = state
        .store
        .get_setting("admin_password_hash")?
        .unwrap_or_default();
    if stored.trim().is_empty() {
        return Err(ApiError("还没有设置管理员密码，请先完成初始设置".into()));
    }
    if !verify_password(&req.password, &stored) {
        // 失败时的固定延迟，简单挡一下爆破
        tokio::time::sleep(Duration::from_millis(800)).await;
        return Err(ApiError("密码不正确".into()));
    }
    let (token, csrf) = new_session(&state, &headers, &stored).await?;
    Ok((
        [(header::SET_COOKIE, session_cookie(&token))],
        Json(json!({ "csrf": csrf })),
    )
        .into_response())
}

pub async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Json<Value> {
    if let Some(token) = cookie_value(&headers, "qm_session") {
        let _ = state.store.drop_session(&token);
    }
    Json(json!({ "ok": true }))
}

pub async fn me(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Json<Value> {
    let csrf = match cookie_value(&headers, "qm_session") {
        Some(token) => state
            .store
            .get_session(&token)
            .ok()
            .flatten()
            .filter(|(_, at)| now() - *at <= crate::web::SESSION_IDLE_SECS)
            .map(|(csrf, _)| csrf),
        None => None,
    };
    Json(json!({
        "logged_in": csrf.is_some(),
        "csrf": csrf,
        "needs_setup": state.needs_setup(),
        "setup_code_hint": if state.needs_setup() { state.setup_code.is_some() } else { false },
    }))
}

#[derive(Deserialize)]
pub struct SetupReq {
    code: String,
    password: String,
}

pub async fn setup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<SetupReq>,
) -> ApiResult<Response> {
    if !state.needs_setup() {
        return Err(ApiError("已经设置过管理员密码".into()));
    }
    let ok = match &state.setup_code {
        Some(code) => code == req.code.trim(),
        None => false,
    };
    if !ok {
        return Err(ApiError("设置码不正确（看容器日志里的初始设置码）".into()));
    }
    if req.password.chars().count() < 8 {
        return Err(ApiError("管理员密码至少 8 位".into()));
    }
    let hash = hash_password(&req.password)?;
    state.store.replace_password(Some(""), &hash, None)?;
    let (token, csrf) = new_session(&state, &headers, &hash).await?;
    Ok((
        [(header::SET_COOKIE, session_cookie(&token))],
        Json(json!({ "csrf": csrf })),
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct PasswordReq {
    old: String,
    new: String,
}

pub async fn change_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<PasswordReq>,
) -> ApiResult<Json<Value>> {
    let stored = state
        .store
        .get_setting("admin_password_hash")?
        .unwrap_or_default();
    if !verify_password(&req.old, &stored) {
        tokio::time::sleep(Duration::from_millis(500)).await;
        return Err(ApiError("原密码不正确".into()));
    }
    if req.new.chars().count() < 8 {
        return Err(ApiError("新密码至少 8 位".into()));
    }
    let token = cookie_value(&headers, "qm_session");
    state
        .store
        .replace_password(Some(&stored), &hash_password(&req.new)?, token.as_deref())?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- 概览 ----------

#[derive(Deserialize)]
pub struct OverviewQuery {
    #[serde(default)]
    transfers: bool,
}

// MySQL 文件级备份与普通目录采用同一容量口径。镜像看索引，只有归档看单轮上传量。
fn capacity_mode(job: &crate::model::JobRow) -> &str {
    if job.kind != "mysql" {
        return &job.kind;
    }
    match serde_json::from_str::<MysqlOptions>(&job.options_json) {
        Ok(opts) if opts.mode.trim().eq_ignore_ascii_case("mirror") => "mirror",
        Ok(opts) if opts.mode.trim().eq_ignore_ascii_case("archive") => "archive",
        _ => "dump",
    }
}

pub async fn overview(
    State(state): State<Arc<AppState>>,
    Query(query): Query<OverviewQuery>,
) -> ApiResult<Json<Value>> {
    let jobs = state.store.list_jobs()?;
    let destinations = state.store.list_destinations()?;
    let mut job_views = Vec::new();
    let successes = state.store.success_times()?;
    let mut managed = devices::ManagedByJob::default();
    for job in &jobs {
        let last = state.store.list_runs(Some(job.id), 1)?.into_iter().next();
        let next = if job.enabled {
            job.cron
                .as_deref()
                .and_then(|c| crate::scheduler::parse(c).ok())
                .and_then(|s| s.after(&chrono::Local::now()).next())
                .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        } else {
            None
        };
        let mut view = json!({
            "id": job.id,
            "name": job.name,
            "kind": job.kind,
            "enabled": job.enabled,
            "destination_id": job.destination_id,
            "remote_dir": job.remote_dir,
            "cron": job.cron,
            "keep": job.keep,
            "waiting_for_push": mirror::waiting_for_push(&state.store, &job).await,
            "running": state.runner.is_active(job.id).await,
            "drilling": state.runner.has_trigger(job.id, "drill").await,
            "created_at": job.created_at,
            "last_success_at": successes.get(&job.id),
            "last_success_text": successes.get(&job.id).copied().map(fmt_ts),
            "progress": state.runner.progress(job.id).await,
            "last_run": last.map(|r| run_view(&r, Some(&job.name))),
            "next_run": next,
        });
        let mode = capacity_mode(job);
        if job.kind == "mysql" {
            view["mode"] = json!(mode);
            if mode == "dump" {
                let usage = state.store.archive_usage(job.id)?;
                view["mysql_history"] = json!({ "files": usage.files, "bytes": usage.bytes });
                // 比较只用同一次完整导出的数据，旧记录仍可展示整轮上传量。
                if let Some((at, stats)) = usage.latest.filter(|(_, s)| {
                    s.uploaded > 0 && s.failed == 0 && s.uploaded == s.mysql_sizes.len() as u64
                }) {
                    view["mysql_sizes"] = json!(stats.mysql_sizes);
                    view["mysql_sizes_at_text"] = json!(fmt_ts(at));
                    view["mysql_uploaded_bytes"] = json!(stats.uploaded_bytes);
                    view["mysql_uploaded"] = json!(stats.mysql_uploaded);
                } else if let Some((at, sizes)) = state.store.last_mysql_sizes(job.id)? {
                    view["mysql_sizes"] = json!(sizes);
                    view["mysql_sizes_at_text"] = json!(fmt_ts(at));
                }
            }
        }
        if mode == "mirror" {
            if job.kind == "mirror"
                && let Ok(opts) = inbound_options(job)
            {
                let mut details = std::collections::BTreeMap::new();
                view["devices"] = json!(device_usage(&state, job.id, &mut managed, &mut details)?);
                if query.transfers {
                    view["inbox"] = state.transfers.snapshot(&state.store, job, opts, &view, &details);
                    view["transfer"] = json!(details);
                }
            } else {
                let (files, bytes) = state.store.mirror_usage(job.id)?;
                let latest = state.store.last_success_stats(job.id)?;
                view["local_backup"] = json!({
                    "source_bytes": latest.as_ref().and_then(|(_, s)| s.local_bytes),
                    "at_text": latest.map(|(at, _)| fmt_ts(at)),
                    "cloud_bytes": bytes, "files": files,
                });
            }
        } else if mode == "archive" {
            let usage = state.store.archive_usage(job.id)?;
            let latest = usage.latest.filter(|(_, s)| s.uploaded == 1);
            view["local_backup"] = json!({
                "source_bytes": latest.as_ref().and_then(|(_, s)| s.local_bytes),
                "cloud_bytes": latest.as_ref().map(|(_, s)| s.uploaded_bytes),
                "at_text": latest.map(|(at, _)| fmt_ts(at)),
                "history_bytes": usage.bytes, "files": usage.files,
            });
        }
        job_views.push(view);
    }
    let cooldown = get_cooldown(&state.store).filter(|t| *t > now());
    Ok(Json(json!({
        "jobs": job_views,
        "operations": true,
        "health_days": state.store.health_days(),
        "trend": state.store.trend()?,
        "destinations": destinations.len(),
        "cooldown_until": cooldown.map(fmt_ts),
        "version": env!("CARGO_PKG_VERSION"),
        "data_dir": state.config.data_dir.display().to_string(),
        "policy": state.store.policy(),
    })))
}

fn fmt_ts(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

fn run_view(r: &RunRow, job_name: Option<&str>) -> Value {
    json!({
        "id": r.id,
        "job_id": r.job_id,
        "job_name": job_name,
        "trigger": r.trigger,
        "status": r.status,
        "started_at": r.started_at,
        "started_at_text": fmt_ts(r.started_at),
        "finished_at": r.finished_at,
        "finished_at_text": r.finished_at.map(fmt_ts),
        "stats": r.stats_json.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()),
        "error": r.error,
    })
}

// ---------- 目的地 ----------

fn dest_view(
    row: &DestinationRow,
    sealer: &crate::secrets::Sealer,
    store: &crate::store::Store,
) -> Value {
    let cfg = row.config().ok();
    let masked = row
        .secret_sealed
        .as_deref()
        .and_then(|s| sealer.open(s).ok())
        .and_then(|p| serde_json::from_str::<DestSecret>(&p).ok())
        .map(|s| s.masked())
        .unwrap_or_else(|| "未配置".to_string());
    let sync = manifest::get_sync_record(store, row.id);
    json!({
        "id": row.id,
        "name": row.name,
        "kind": row.kind,
        "address": cfg.as_ref().map(|c| c.address.clone()).unwrap_or_default(),
        "root": cfg.as_ref().map(|c| c.root.clone()).unwrap_or_default(),
        "secret_masked": masked,
        "has_secret": row.secret_sealed.is_some(),
        "manifest_synced_at": sync.as_ref().map(|s| s.synced_at),
        "manifest_synced_at_text": sync.as_ref().map(|s| fmt_ts(s.synced_at)),
        "manifest_remote_path": sync.as_ref().map(|s| s.remote_path.clone()),
        "manifest_cleanup_hint": sync.as_ref().and_then(|s| s.cleanup_hint.clone()),
    })
}

pub async fn list_destinations(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let rows = state.store.list_destinations()?;
    Ok(Json(json!({
        "items": rows
            .iter()
            .map(|r| dest_view(r, &state.sealer, &state.store))
            .collect::<Vec<_>>()
    })))
}

#[derive(Deserialize)]
pub struct DestInput {
    name: String,
    address: String,
    root: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

fn build_secret(input: &DestInput) -> Result<Option<DestSecret>, String> {
    let token = input.token.as_deref().unwrap_or("").trim();
    if !token.is_empty() {
        return Ok(Some(DestSecret::Token {
            token: token.to_string(),
        }));
    }
    let user = input.user.as_deref().unwrap_or("").trim();
    let password = input.password.as_deref().unwrap_or("");
    if !user.is_empty() && !password.is_empty() {
        return Ok(Some(DestSecret::Password {
            user: user.to_string(),
            password: password.to_string(),
        }));
    }
    Ok(None)
}

fn seal_secret<T: serde::Serialize>(
    sealer: &crate::secrets::Sealer,
    secret: &T,
) -> Result<String, String> {
    let json = serde_json::to_string(secret).map_err(|e| format!("凭据序列化失败: {e}"))?;
    sealer.seal(&json)
}

fn validate_dest(input: &DestInput) -> ApiResult<(String, String)> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(ApiError("目的地名称不能为空".into()));
    }
    let address = crate::cd2::client::normalize_address(&input.address);
    if address.len() < 10 || (!address.starts_with("http://") && !address.starts_with("https://")) {
        return Err(ApiError(
            "CD2 地址格式不对，例如 http://192.168.8.114:19798".into(),
        ));
    }
    let root = input.root.trim().trim_end_matches('/').to_string();
    if !root.starts_with('/') || root.len() < 2 {
        return Err(ApiError("根路径要以 / 开头，例如 /115open".into()));
    }
    Ok((name.to_string(), root))
}

pub async fn create_destination(
    State(state): State<Arc<AppState>>,
    Json(input): Json<DestInput>,
) -> ApiResult<Json<Value>> {
    let (name, root) = validate_dest(&input)?;
    let secret = build_secret(&input).map_err(ApiError)?;
    let sealed = secret
        .as_ref()
        .map(|s| seal_secret(&state.sealer, s))
        .transpose()?;
    let cfg = DestConfig {
        address: crate::cd2::client::normalize_address(&input.address),
        root,
    };
    let cfg_json = serde_json::to_string(&cfg).map_err(|e| ApiError(e.to_string()))?;
    let id = state
        .store
        .insert_destination(&name, "clouddrive2", &cfg_json, sealed.as_deref())
        .map_err(friendly_unique)?;
    Ok(Json(json!({ "id": id })))
}

pub async fn update_destination(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<DestInput>,
) -> ApiResult<Json<Value>> {
    let (name, root) = validate_dest(&input)?;
    // 改根路径前确认该目的地所有任务的远端目录都在新根路径之下（且不落入保留目录）
    let mut outside: Vec<String> = Vec::new();
    for job in state.store.list_jobs()? {
        if job.destination_id != id {
            continue;
        }
        if state.runner.is_active(job.id).await {
            return Err(ApiError(format!(
                "任务「{}」正在运行或排队，请结束后再修改目的地",
                job.name
            )));
        }
        if !path_within_root(&job.remote_dir, &root)
            || manifest::is_reserved_path(&root, &job.remote_dir)
        {
            outside.push(format!("{}（{}）", job.name, job.remote_dir));
        }
    }
    if !outside.is_empty() {
        return Err(ApiError(format!(
            "以下任务不在新根路径 {} 内或会进入保留目录，不能保存：{}。请选用兼容的根路径，换盘请另建目的地和任务",
            root,
            outside.join("、")
        )));
    }
    let sealed = match build_secret(&input).map_err(ApiError)? {
        Some(secret) => Some(seal_secret(&state.sealer, &secret)?),
        None => None, // 不改凭据
    };
    let cfg = DestConfig {
        address: crate::cd2::client::normalize_address(&input.address),
        root,
    };
    let cfg_json = serde_json::to_string(&cfg).map_err(|e| ApiError(e.to_string()))?;
    state
        .store
        .update_destination(id, &name, &cfg_json, sealed.as_deref())
        .map_err(friendly_unique)?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn delete_destination(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    state.store.delete_destination(id)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct ProbeInput {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    address: String,
    #[serde(default)]
    root: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

pub async fn probe_unsaved_destination(
    State(state): State<Arc<AppState>>,
    Json(input): Json<ProbeInput>,
) -> ApiResult<Json<Value>> {
    // 优先用已保存的凭据（前端不会拿到明文令牌）
    let (address, root, secret) = if let Some(id) = input.id {
        let row = state
            .store
            .get_destination(id)?
            .ok_or_else(|| ApiError("目的地不存在".into()))?;
        let cfg = row.config().map_err(ApiError)?;
        let secret = decrypt_secret(&state.sealer, &row)?;
        let address = if input.address.trim().is_empty() {
            cfg.address
        } else {
            crate::cd2::client::normalize_address(&input.address)
        };
        let root = if input.root.trim().is_empty() {
            cfg.root
        } else {
            input.root.trim().trim_end_matches('/').to_string()
        };
        (address, root, secret)
    } else {
        let secret = build_secret(&DestInput {
            name: String::new(),
            address: input.address.clone(),
            root: input.root.clone(),
            token: input.token.clone(),
            user: input.user.clone(),
            password: input.password.clone(),
        })
        .map_err(ApiError)?
        .ok_or_else(|| ApiError("请填写 API Token 或账号密码".into()))?;
        (
            crate::cd2::client::normalize_address(&input.address),
            input.root.trim().trim_end_matches('/').to_string(),
            secret,
        )
    };

    let policy = state.store.policy();
    let dest = Cd2Destination::new(&address, secret, &root, &policy)
        .map_err(|e| ApiError(e.to_string()))?;
    let report = dest.probe().await.map_err(|e| ApiError(e.to_string()))?;
    let missing = report.missing.clone();
    Ok(Json(json!({
        "report": report,
        "missing_permissions": missing,
    })))
}

pub async fn probe_destination(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    probe_unsaved_destination(
        State(state),
        Json(ProbeInput {
            id: Some(id),
            address: String::new(),
            root: String::new(),
            token: None,
            user: None,
            password: None,
        }),
    )
    .await
}

fn rec(steps: &mut Vec<Value>, ok: bool, name: &str, detail: impl Into<String>) {
    steps.push(json!({"ok": ok, "name": name, "detail": detail.into()}));
}

/// 自检：往 <根路径>/_selftest 上传一个随机小文件，读回比对，再删掉。
///
/// 覆盖的链路：建立目录 → 流式上传（CD2 收数据后自己传 115）→ 等上传完成 →
/// 定点查询大小 → 经 CD2 的下载地址读回比对 → 删除。
pub async fn selftest_destination(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let row = state
        .store
        .get_destination(id)?
        .ok_or_else(|| ApiError("目的地不存在".into()))?;
    let cfg = row.config().map_err(ApiError)?;
    let dest = destination_for(&state, id).await?;
    let dir = format!("{}/_selftest", cfg.root.trim_end_matches('/'));

    let mut steps: Vec<Value> = Vec::new();
    run_selftest(&dest, &dir, &mut steps).await;
    // 不管成败都把整个自检目录删掉（里面可能有失败残留的 .bmpart）
    if let Err(e) = dest.delete(&dir).await {
        rec(&mut steps, false, "清理自检目录", e.to_string());
    }

    let ok = steps.iter().all(|s| s["ok"].as_bool().unwrap_or(false));
    Ok(Json(json!({"ok": ok, "steps": steps})))
}

/// 自检的各个步骤。失败就停下，清理交给调用方。
async fn run_selftest(dest: &Cd2Destination, dir: &str, steps: &mut Vec<Value>) {
    // 1. 建目录
    if let Err(e) = dest.ensure_dir(dir).await {
        rec(steps, false, "创建自检目录", e.to_string());
        return;
    }
    rec(steps, true, "创建自检目录", dir);

    // 2. 准备随机内容
    let mut payload = vec![0u8; 64 * 1024];
    rand::fill(&mut payload[..]);
    let name = format!(
        "selftest-{}.bin",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    );
    let dst = crate::destination::join_path(dir, &name);
    let len = payload.len() as u64;

    // 3. 上传（含等待 CD2 传到 115、大小校验、临时名转正）
    let outcome = dest
        .upload(crate::destination::UploadRequest {
            dst_path: &dst,
            reader: Box::new(std::io::Cursor::new(payload.clone())),
            expected_len: Some(len),
            expect_existing: false,
            progress: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            immediate: true,
        })
        .await;
    match outcome {
        Ok(out) => rec(
            steps,
            true,
            "上传并等 CD2 传到 115",
            format!("{} 字节", out.size),
        ),
        Err(e) => {
            rec(steps, false, "上传并等 CD2 传到 115", e.to_string());
            return;
        }
    }

    // 4. 定点查询校验
    match dest.stat(&dst).await {
        Ok(Some(entry)) => {
            let size_ok = entry.size.max(0) as u64 == len;
            rec(
                steps,
                size_ok,
                "查询远端大小",
                format!("远端 {} 字节，本地 {} 字节", entry.size, len),
            );
        }
        Ok(None) => rec(steps, false, "查询远端大小", "上传完成后查不到该文件"),
        Err(e) => rec(steps, false, "查询远端大小", e.to_string()),
    }

    // 5. 经 CD2 读回比对
    match dest.read_small(&dst, 4 * 1024 * 1024).await {
        Ok(back) => {
            let same = back == payload;
            rec(
                steps,
                same,
                "经 CD2 读回比对",
                if same {
                    format!("{} 字节完全一致", back.len())
                } else {
                    format!("内容不一致：远端 {} 字节", back.len())
                },
            );
        }
        Err(e) => rec(steps, false, "经 CD2 读回比对", e.to_string()),
    }

    // 6. 删除自检文件
    match dest.delete(&dst).await {
        Ok(()) => rec(steps, true, "删除自检文件", &dst),
        Err(e) => rec(steps, false, "删除自检文件", e.to_string()),
    }
}

fn decrypt_secret(
    sealer: &crate::secrets::Sealer,
    row: &DestinationRow,
) -> Result<DestSecret, String> {
    let sealed = row
        .secret_sealed
        .as_deref()
        .ok_or_else(|| format!("目的地 {} 还没有配置凭据", row.name))?;
    let plain = sealer.open(sealed)?;
    serde_json::from_str(&plain).map_err(|e| format!("目的地凭据损坏: {e}"))
}

async fn destination_for(state: &AppState, id: i64) -> ApiResult<Cd2Destination> {
    let row = state
        .store
        .get_destination(id)?
        .ok_or_else(|| ApiError("目的地不存在".into()))?;
    let cfg = row.config().map_err(ApiError)?;
    let secret = decrypt_secret(&state.sealer, &row)?;
    let policy = state.store.policy();
    Cd2Destination::new(&cfg.address, secret, &cfg.root, &policy)
        .map_err(|e| ApiError(e.to_string()))
}

#[derive(Deserialize)]
pub struct CreateTokenReq {
    address: String,
    user: String,
    password: String,
    root: String,
    #[serde(default)]
    name: Option<String>,
}

/// 用 CD2 账号密码换一个最小权限的 API Token。账号密码只用这一次，不保存。
pub async fn create_cd2_token(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateTokenReq>,
) -> ApiResult<Json<Value>> {
    let root = req.root.trim().trim_end_matches('/').to_string();
    if !root.starts_with('/') || root.len() < 2 {
        return Err(ApiError("根路径要以 / 开头，例如 /115open".into()));
    }
    if req.user.trim().is_empty() || req.password.is_empty() {
        return Err(ApiError("需要 CD2 的账号和密码".into()));
    }
    let policy = state.store.policy();
    let client = crate::cd2::Cd2Client::new(
        &req.address,
        DestSecret::Password {
            user: req.user.trim().to_string(),
            password: req.password.clone(),
        },
        &policy,
    )
    .map_err(|e| ApiError(e.to_string()))?;

    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("quantumark")
        .to_string();

    let permissions = crate::pb::TokenPermissions {
        allow_list: true,
        allow_read: true,
        allow_create_folder: true,
        allow_create_file: true,
        allow_write: true,
        allow_rename: true,
        allow_delete: true,
        allow_get_space_info: true,
        allow_view_runtime_info: true,
        allow_get_transfer_tasks: true,
        ..Default::default()
    };
    let info = client
        .create_token(crate::pb::CreateTokenRequest {
            root_dir: root,
            permissions: Some(permissions),
            friendly_name: name,
            expires_in: None,
            enable_grpc_log: Some(true),
            enable_stream_file_log: Some(true),
        })
        .await
        .map_err(|e| ApiError(e.to_string()))?;
    Ok(Json(json!({
        "token": info.token,
        "root_dir": info.root_dir,
        "friendly_name": info.friendly_name,
    })))
}

// ---------- 任务 ----------

fn friendly_unique(err: String) -> ApiError {
    if err.contains("UNIQUE") {
        ApiError("名称已被占用，换一个".to_string())
    } else {
        ApiError(err)
    }
}

fn normalize_options(kind: JobKind, value: &Value) -> ApiResult<String> {
    let text = match kind {
        JobKind::Mirror => {
            let opts: MirrorOptions = serde_json::from_value(value.clone())
                .map_err(|e| ApiError(format!("参数不正确: {e}")))?;
            let opts = MirrorOptions {
                source: opts.source.trim().to_string(),
                ..opts
            };
            if opts.source.is_empty() {
                return Err(ApiError("源目录不能为空".into()));
            }
            if opts.delete_local && opts.sync_delete {
                return Err(ApiError(
                    "「上传后删除本地」和「同步删除云端」不能同时开启".into(),
                ));
            }
            if let Some(inbound) = &opts.inbound {
                // 兜底校验：正常路径由「多设备入站」页构造（`build_inbound_options`），
                // 这里的错误只会被旧客户端或手工构造的请求看到。
                if !opts.delete_local || opts.sync_delete || opts.local_trash.is_some() {
                    return Err(ApiError(
                        "内部错误：入站任务参数不一致（请从「多设备入站」页编辑）".into(),
                    ));
                }
                inbound.validate().map_err(ApiError)?;
            }
            if let Some(trash) = opts
                .local_trash
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !trash.starts_with('/') {
                    return Err(ApiError("本地回收目录要写绝对路径".into()));
                }
                let base = format!("{}/", opts.source.trim_end_matches('/'));
                if trash == opts.source.trim_end_matches('/') || trash.starts_with(&base) {
                    return Err(ApiError("本地回收目录不能放在源目录里面".into()));
                }
            }
            serde_json::to_string(&opts)
        }
        JobKind::Archive => {
            let opts: ArchiveOptions = serde_json::from_value(value.clone())
                .map_err(|e| ApiError(format!("参数不正确: {e}")))?;
            let opts = ArchiveOptions {
                source: opts.source.trim().to_string(),
                ..opts
            };
            if opts.source.is_empty() {
                return Err(ApiError("源目录不能为空".into()));
            }
            serde_json::to_string(&opts)
        }
        JobKind::Mysql => {
            let opts: MysqlOptions = serde_json::from_value(value.clone())
                .map_err(|e| ApiError(format!("参数不正确: {e}")))?;
            let mode = if opts.mode.trim().is_empty() {
                "dump".to_string()
            } else {
                opts.mode.trim().to_lowercase()
            };
            let opts = MysqlOptions {
                host: opts.host.trim().to_string(),
                user: opts.user.trim().to_string(),
                source: opts.source.trim().to_string(),
                mode: mode.clone(),
                ..opts
            };
            match mode.as_str() {
                "dump" => {
                    if opts.host.is_empty() || opts.user.is_empty() {
                        return Err(ApiError("连库导出需要填数据库地址和用户名".into()));
                    }
                }
                "archive" | "mirror" => {
                    if opts.source.is_empty() {
                        return Err(ApiError("备份数据目录需要填数据目录路径".into()));
                    }
                }
                _ => {
                    return Err(ApiError(
                        "备份方式只能是 dump（连库导出）/ archive（打包数据目录）/ mirror（同步数据目录）"
                            .into(),
                    ));
                }
            }
            serde_json::to_string(&opts)
        }
    };
    text.map_err(|e| ApiError(e.to_string()))
}

fn validate_remote_dir(state: &AppState, dest_id: i64, remote_dir: &str) -> ApiResult<String> {
    let row = state
        .store
        .get_destination(dest_id)?
        .ok_or_else(|| ApiError("目的地不存在".into()))?;
    let cfg = row.config().map_err(ApiError)?;
    let dir = remote_dir.trim().trim_end_matches('/').to_string();
    if !dir.starts_with('/') || dir.len() < 2 {
        return Err(ApiError("远端目录要以 / 开头，例如 /115open/backup".into()));
    }
    if !path_within_root(&dir, &cfg.root) {
        return Err(ApiError(format!(
            "远端目录必须在目的地的根路径 {} 之下（当前: {}）",
            cfg.root, dir
        )));
    }
    if manifest::is_reserved_path(&cfg.root, &dir) {
        return Err(ApiError(format!(
            "远端目录 {} 位于 QuantumArk 保留目录 <根路径>/quantumark/ 之下，请换一个目录",
            dir
        )));
    }
    Ok(dir)
}

#[derive(Deserialize)]
pub struct JobInput {
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    kind: String,
    destination_id: i64,
    remote_dir: String,
    #[serde(default)]
    cron: Option<String>,
    #[serde(default)]
    keep: Option<i64>,
    options: Value,
    /// 数据库密码（连库导出用）；留空表示不修改
    #[serde(default)]
    mysql_password: Option<String>,
    /// 清空已保存的数据库密码
    #[serde(default)]
    clear_mysql_password: bool,
}

fn default_true() -> bool {
    true
}

struct PreparedJob {
    name: String,
    enabled: bool,
    kind: JobKind,
    destination_id: i64,
    remote_dir: String,
    cron: Option<String>,
    keep: Option<i64>,
    options_json: String,
    secret_sealed: Option<String>,
}

fn prepare_job(state: &AppState, input: &JobInput) -> ApiResult<PreparedJob> {
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError("任务名称不能为空".into()));
    }
    let kind = JobKind::parse(&input.kind).map_err(ApiError)?;
    let remote_dir = validate_remote_dir(state, input.destination_id, &input.remote_dir)?;
    let cron = input
        .cron
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(expr) = &cron {
        crate::scheduler::parse(expr).map_err(|e| ApiError(format!("cron 表达式无效: {e}")))?;
    }
    if let Some(keep) = input.keep {
        if !(1..=3650).contains(&keep) {
            return Err(ApiError("保留份数要在 1 到 3650 之间".into()));
        }
    }
    let options_json = normalize_options(kind, &input.options)?;

    // 数据库密码只对「连库导出」有意义，加密存储；留空表示保留旧值
    let secret_sealed = match kind {
        JobKind::Mysql => {
            let is_dump = serde_json::from_str::<MysqlOptions>(&options_json)
                .map(|o| o.mode == "dump")
                .unwrap_or(false);
            if !is_dump {
                None
            } else if input.clear_mysql_password {
                Some(seal_secret(&state.sealer, &JobSecret::default())?)
            } else if let Some(pw) = input.mysql_password.as_deref().filter(|s| !s.is_empty()) {
                Some(seal_secret(
                    &state.sealer,
                    &JobSecret {
                        mysql_password: Some(pw.to_string()),
                    },
                )?)
            } else {
                None
            }
        }
        _ => None,
    };

    Ok(PreparedJob {
        name,
        enabled: input.enabled,
        kind,
        destination_id: input.destination_id,
        remote_dir,
        cron,
        keep: input.keep,
        options_json,
        secret_sealed,
    })
}

pub async fn list_jobs(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let jobs = state.store.list_jobs()?;
    let dests = state.store.list_destinations()?;
    let origins = state.store.api_task_names()?;
    let mut items = Vec::new();
    for job in &jobs {
        let dest_name = dests
            .iter()
            .find(|d| d.id == job.destination_id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "(已删除)".to_string());
        let last = state.store.list_runs(Some(job.id), 1)?.into_iter().next();
        let next = if job.enabled {
            job.cron
                .as_deref()
                .and_then(|c| crate::scheduler::parse(c).ok())
                .and_then(|s| s.after(&chrono::Local::now()).next())
                .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        } else {
            None
        };
        items.push(json!({
            "id": job.id,
            "api_app": origins.get(&job.id),
            "name": job.name,
            "enabled": job.enabled,
            "kind": job.kind,
            "destination_id": job.destination_id,
            "destination_name": dest_name,
            "remote_dir": job.remote_dir,
            "cron": job.cron,
            "keep": job.keep,
            "options": serde_json::from_str::<Value>(&job.options_json).unwrap_or(Value::Null),
            "has_secret": job.secret_sealed.is_some(),
            "drilling": state.runner.has_trigger(job.id, "drill").await,
            "waiting_for_push": mirror::waiting_for_push(&state.store, &job).await,
            "running": state.runner.is_active(job.id).await,
            "last_run": last.map(|r| run_view(&r, Some(&job.name))),
            "next_run": next,
        }));
    }
    Ok(Json(json!({ "items": items })))
}

pub async fn create_job(
    State(state): State<Arc<AppState>>,
    Json(input): Json<JobInput>,
) -> ApiResult<Json<Value>> {
    let job = prepare_job(&state, &input)?;
    let id = state
        .store
        .insert_job(
            &job.name,
            job.enabled,
            job.kind.as_str(),
            job.destination_id,
            &job.remote_dir,
            job.cron.as_deref(),
            job.keep,
            &job.options_json,
            job.secret_sealed.as_deref(),
        )
        .map_err(friendly_unique)?;
    Ok(Json(json!({ "id": id })))
}

pub async fn update_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<JobInput>,
) -> ApiResult<Json<Value>> {
    if state.runner.is_active(id).await {
        return Err(ApiError("任务正在运行，先停止再改".into()));
    }
    if inbound_job(&state, id).is_ok() {
        return Err("入站计划请在设备管理的 NAS 上传计划中编辑".into());
    }
    let job = prepare_job(&state, &input)?;
    state
        .store
        .update_job(
            id,
            &job.name,
            job.enabled,
            job.destination_id,
            &job.remote_dir,
            job.cron.as_deref(),
            job.keep,
            &job.options_json,
            job.secret_sealed.as_deref(),
        )
        .map_err(friendly_unique)?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn delete_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    if state.runner.is_active(id).await {
        return Err(ApiError("任务正在运行，先停止再删".into()));
    }
    state.store.delete_job(id)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct JobEnabled {
    enabled: bool,
}

/// 只切换定时状态，避免重写目录、入站选项和已加密的凭据。
pub async fn set_job_enabled(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<JobEnabled>,
) -> ApiResult<Json<Value>> {
    state.store.set_job_enabled(id, input.enabled)?;
    Ok(Json(json!({ "id": id, "enabled": input.enabled })))
}

pub async fn run_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    state
        .store
        .get_job(id)?
        .ok_or_else(|| ApiError("任务不存在".into()))?;
    state.runner.enqueue(id, "manual").await.map_err(ApiError)?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn stop_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    state.runner.stop(id).await.map_err(ApiError)?;
    Ok(Json(json!({ "ok": true })))
}

/// 重置某个任务的索引：下次运行会重新做一次首次认领。
pub async fn reset_index(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    if state.runner.is_active(id).await {
        return Err(ApiError("任务正在运行，先停止".into()));
    }
    state.store.clear_files(id)?;
    state.store.clear_dirs(id)?;
    // 入站任务：失败隔离与单轮游标也一起清掉，否则重置后首轮会从队列中间开始、
    // 且被隔离的文件仍然传不了。删除账本不清——未终态请求是客户端仍然有效的删除意图。
    reset_inbound_state(&state.store, id);
    Ok(Json(json!({ "ok": true })))
}

/// 只读预览，扫描和索引比对均在阻塞线程执行。
pub async fn dry_run_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let job = state
        .store
        .get_job(id)?
        .ok_or_else(|| ApiError("任务不存在".into()))?;
    if state.runner.is_active(id).await {
        return Err("任务正在运行或排队，请结束后再预览".into());
    }
    state.store.check_api_source(&job, &state.config.data_dir)?;
    validate_remote_dir(&state, job.destination_id, &job.remote_dir)?;
    let waiting = mirror::waiting_for_push(&state.store, &job).await;
    let store = state.store.clone();
    let result = tokio::task::spawn_blocking(move || preview::build(&store, &job, waiting))
        .await
        .map_err(|e| ApiError(format!("生成预览失败: {e}")))??;
    Ok(Json(result))
}

// ---------- 多设备入站（投递队列） ----------
//
// 这些接口只读本地库与运行统计，**绝不调用 Destination 的任何方法**。
// 云端目录的每一次列取都计配额，而入站队列的真相在 store 里。

/// 把 `MirrorOptions.inbound` 解析出来（不是入站任务返回错误）。
fn inbound_options(job: &crate::model::JobRow) -> ApiResult<MirrorOptions> {
    let opts: MirrorOptions = serde_json::from_str(&job.options_json)
        .map_err(|e| ApiError(format!("任务参数损坏: {e}")))?;
    if opts.inbound.is_none() {
        return Err(ApiError("这个任务不是多设备入站任务".into()));
    }
    Ok(opts)
}

fn inbound_job(state: &AppState, id: i64) -> ApiResult<(crate::model::JobRow, MirrorOptions)> {
    let job = state
        .store
        .get_job(id)?
        .ok_or_else(|| ApiError("任务不存在".into()))?;
    let opts = inbound_options(&job)?;
    Ok((job, opts))
}

/// 源目录换过之后，相对路径的含义就变了：单轮游标和失败隔离都得清掉。
/// 设备表**不**清——设备名是投递目录的第一层，和队列子目录无关。
fn reset_inbound_state(store: &crate::store::Store, id: i64) {
    let _ = store.clear_inbound_failures(id);
    let _ = store.delete_setting(&format!("inbound_cursor_{id}"));
}

/// 队列在共享里的子目录：留空时按队列名派生。
///
/// 投递目录的第一层就是设备名，所以每个队列必须有自己的子目录——否则两个队列
/// 共用一个源目录时会互相把对方的文件传走删掉。
fn inbound_queue_subdir(subdir: Option<&str>, queue_name: &str) -> ApiResult<String> {
    let raw = subdir.map(str::trim).filter(|s| !s.is_empty());
    let seg = match raw {
        Some(s) => s.trim_matches('/').to_string(),
        None => crate::jobs::restore::sanitize_dir_segment(queue_name),
    };
    if !mirror::is_safe_rel(&seg) || seg.chars().any(char::is_control) || seg.contains(':') {
        return Err(ApiError(
            "队列子目录不能是绝对路径，也不能包含 .. 或空段".into(),
        ));
    }
    Ok(seg)
}

/// 构造一个**自洽**的入站任务参数：删除相关的三个开关由这里写死，不接受调用方传入。
///
/// 存库形态仍是 `kind='mirror'` + `options.inbound`，执行路径（`jobs/mirror.rs` 的
/// inbound 分支）完全不变；全局入站源只提供新建时的默认路径与默认参数。
fn build_inbound_options(
    global: &InboundSource,
    subdir: Option<&str>,
    queue_name: &str,
    exclude: Option<Vec<String>>,
    inbound: Option<InboundOptions>,
) -> ApiResult<MirrorOptions> {
    let base = global.path.trim().trim_end_matches('/');
    if !base.starts_with('/') || base.len() < 2 {
        return Err(ApiError(
            "投递目录要写容器内的绝对路径，例如 /upload".into(),
        ));
    }
    let seg = inbound_queue_subdir(subdir, queue_name)?;
    let params = inbound.unwrap_or_else(|| global.defaults.clone());
    params.validate().map_err(ApiError)?;
    Ok(MirrorOptions {
        source: format!("{base}/{seg}"),
        include: Vec::new(),
        exclude: exclude.unwrap_or_else(crate::model::default_excludes),
        sync_delete: false,
        skip_adopt: false,
        delete_local: true,
        local_trash: None,
        inbound: Some(params),
    })
}

pub async fn inbound_source_get(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let source = state.store.inbound_source();
    let path = source.as_ref().map(|s| s.path.as_str()).unwrap_or(&state.config.inbound_dir);
    let check = check_dir_writable(path);
    Ok(Json(json!({
        "source": source,
        "smb_share": state.config.smb_share.as_deref().and_then(|s| crate::jobs::inbound::windows_share(s).ok()),
        "writable": check,
        "shortcuts": detect_local_shortcuts(),
    })))
}

#[derive(Deserialize)]
pub struct InboundSourceInput {
    path: String,
    #[serde(default)]
    defaults: Option<InboundOptions>,
}

pub async fn inbound_source_put(
    State(state): State<Arc<AppState>>,
    Json(input): Json<InboundSourceInput>,
) -> ApiResult<Json<Value>> {
    let path = input.path.trim().trim_end_matches('/').to_string();
    if !path.starts_with('/') || path.len() < 2 {
        return Err(ApiError(
            "投递目录要写容器内的绝对路径，例如 /upload".into(),
        ));
    }
    // 队列要能排空：目录必须存在且可写，否则上传成功后删不掉本地文件。
    let check = check_dir_writable(&path);
    if !check.exists || !check.writable {
        return Err(ApiError(format!(
            "投递目录不存在或不可写：{}",
            check.reason.unwrap_or_else(|| "未知原因".into())
        )));
    }
    let defaults = input.defaults.unwrap_or_default();
    defaults.validate().map_err(ApiError)?;
    state.store.set_inbound_source(&InboundSource {
        path: path.clone(),
        defaults,
    })?;
    Ok(Json(json!({ "ok": true, "path": path })))
}

pub async fn inbound_source_delete(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    // 队列编辑要用全局源（新队列的路径与默认参数都从它来）。留着队列却删掉源，
    // 用户会发现队列能跑、点编辑却报「先配置投递目录」——不如直接说清楚。
    let queues = state
        .store
        .list_jobs()?
        .into_iter()
        .filter(|j| inbound_options(j).is_ok())
        .count();
    if queues > 0 {
        return Err(ApiError(format!(
            "还有 {queues} 个队列在用这个投递目录，请先删除它们"
        )));
    }
    state.store.clear_inbound_source()?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct InboundJobInput {
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    destination_id: i64,
    remote_dir: String,
    #[serde(default)]
    cron: Option<String>,
    /// 队列在共享里的子目录；留空 = 由队列名派生
    #[serde(default)]
    subdir: Option<String>,
    #[serde(default)]
    exclude: Option<Vec<String>>,
    /// 覆盖全局默认参数；留空 = 用当前全局默认值
    #[serde(default)]
    inbound: Option<InboundOptions>,
}

fn prepare_inbound_job(
    state: &AppState,
    input: &InboundJobInput,
) -> ApiResult<(PreparedJob, MirrorOptions)> {
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError("队列名称不能为空".into()));
    }
    let global = state
        .store
        .inbound_source()
        .ok_or_else(|| ApiError("请先在「多设备入站」页配置投递目录".into()))?;
    let remote_dir = validate_remote_dir(state, input.destination_id, &input.remote_dir)?;
    let cron = input
        .cron
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(expr) = &cron {
        crate::scheduler::parse(expr).map_err(|e| ApiError(format!("cron 表达式无效: {e}")))?;
    }
    let opts = build_inbound_options(
        &global,
        input.subdir.as_deref(),
        &name,
        input.exclude.clone(),
        input.inbound.clone(),
    )?;
    let options_json = serde_json::to_string(&opts).map_err(|e| ApiError(e.to_string()))?;
    Ok((
        PreparedJob {
            name,
            enabled: input.enabled,
            kind: JobKind::Mirror,
            destination_id: input.destination_id,
            remote_dir,
            cron,
            keep: None,
            options_json,
            secret_sealed: None,
        },
        opts,
    ))
}

// 名称清理后可能重名。共享目录必须互不包含，避免一个计划清空另一个的文件。
fn check_inbound_overlap(state: &AppState, source: &str, skip: Option<i64>) -> ApiResult<()> {
    let path = std::path::PathBuf::from(source.to_lowercase());
    for job in state.store.list_jobs()? {
        if Some(job.id) == skip {
            continue;
        }
        if let Ok(other) = inbound_options(&job) {
            let other = std::path::PathBuf::from(other.source.to_lowercase());
            if path.starts_with(&other) || other.starts_with(&path) {
                return Err(ApiError(format!("投递子目录与「{}」重叠，请更换名称或子目录", job.name)));
            }
        }
    }
    Ok(())
}

pub async fn create_inbound_job(
    State(state): State<Arc<AppState>>,
    Json(input): Json<InboundJobInput>,
) -> ApiResult<Json<Value>> {
    let (job, opts) = prepare_inbound_job(&state, &input)?;
    check_inbound_overlap(&state, &opts.source, None)?;
    let id = state
        .store
        .insert_job(
            &job.name,
            job.enabled,
            job.kind.as_str(),
            job.destination_id,
            &job.remote_dir,
            job.cron.as_deref(),
            job.keep,
            &job.options_json,
            job.secret_sealed.as_deref(),
        )
        .map_err(friendly_unique)?;
    Ok(Json(json!({ "id": id })))
}

pub async fn update_inbound_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<InboundJobInput>,
) -> ApiResult<Json<Value>> {
    if state.runner.is_active(id).await {
        return Err(ApiError("任务正在运行，先停止再改".into()));
    }
    let (old_job, old_opts) = inbound_job(&state, id)?;
    let (job, opts) = prepare_inbound_job(&state, &input)?;
    check_inbound_overlap(&state, &opts.source, Some(id))?;
    let moved =
        old_job.destination_id != job.destination_id || old_job.remote_dir != job.remote_dir;
    if moved {
        state.store.check_job_relocation(id)?;
    }
    if (old_opts.source != opts.source || moved)
        && state.store.managed(None)?.iter().any(|d| d.job == id && d.secret.is_some())
    {
        return Err("更换位置前请撤销关联设备的脚本授权，修改后重新安装".into());
    }
    state
        .store
        .update_job(
            id,
            &job.name,
            job.enabled,
            job.destination_id,
            &job.remote_dir,
            job.cron.as_deref(),
            job.keep,
            &job.options_json,
            job.secret_sealed.as_deref(),
        )
        .map_err(friendly_unique)?;
    // 保存被拒绝时保留旧队列的游标和失败隔离。
    if old_job.name != job.name || old_opts.source != opts.source {
        reset_inbound_state(&state.store, id);
    }
    Ok(Json(json!({ "ok": true })))
}

fn fmt_ts_opt(ts: Option<i64>) -> Option<String> {
    ts.map(fmt_ts)
}

fn device_usage(
    state: &AppState,
    id: i64,
    managed: &mut devices::ManagedByJob,
    details: &mut transfers::Details,
) -> ApiResult<Vec<Value>> {
    let store = &state.store;
    let mut usage = store.inbound_usage(id)?;
    // 已登记但尚未上传的设备也计入总数，恢复回填的索引可独立参与统计。
    let mut sources = std::collections::BTreeMap::new();
    for d in store.list_inbound_devices(id)? {
        usage.entry(d.name.clone()).or_default();
        details.insert(d.name.clone(), json!({"uploaded_at":fmt_ts_opt(d.last_success_at)}));
        if let (Some(bytes), Some(files), Some(at)) = (d.source_bytes, d.source_files, d.source_at_ns) {
            sources.insert(d.name, json!({
                "bytes": bytes, "files": files, "at_text": fmt_ts(at / 1_000_000_000),
            }));
        }
    }
    devices::add_sources(state, managed.for_job(store, id)?, &mut sources, details)?;
    Ok(usage.into_iter().map(|(name, (files, bytes))| {
        json!({ "name": name, "files": files, "bytes": bytes, "source": sources.get(&name) })
    }).collect())
}

pub async fn inbound_overview(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let mut items = Vec::new();
    for job in state.store.list_jobs()? {
        let Ok(opts) = inbound_options(&job) else {
            continue;
        };
        let last = state.store.list_runs(Some(job.id), 1)?.into_iter().next();
        let stats = last
            .as_ref()
            .and_then(|r| r.stats_json.as_deref())
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let failures = state.store.list_inbound_failures(job.id, true)?.len();
        let devices: Vec<Value> = state.store.list_inbound_devices(job.id)?
            .into_iter()
            .map(|d| json!({
                "name": d.name,
                "last_success": fmt_ts_opt(d.last_success_at),
            }))
            .collect();
        let pending = state
            .store
            .list_tombstones(job.id, Some(crate::model::tombstone_status::PENDING_CONFIRM), 500)?
            .len();
        items.push(json!({
            "job_id": job.id,
            "devices": devices,
            "name": job.name,
            "enabled": job.enabled,
            "source": opts.source,
            "remote_dir": job.remote_dir,
            "cron": job.cron,
            "inbound": opts.inbound,
            "waiting_for_push": mirror::waiting_for_push(&state.store, &job).await,
            "running": state.runner.is_active(job.id).await,
            "last_run": last.map(|r| run_view(&r, Some(&job.name))),
            "stats": stats,
            "scan_at": fmt_ts_opt(stats.as_ref().and_then(|s| s["scan_at"].as_i64())),
            "backlog_files": stats.as_ref().and_then(|s| s["backlog_files"].as_u64()).unwrap_or(0),
            "backlog_bytes": stats.as_ref().and_then(|s| s["backlog_bytes"].as_u64()).unwrap_or(0),
            "pressure": stats.as_ref().and_then(|s| s["pressure"].as_bool()).unwrap_or(false),
            "quarantined": failures,
            "pending_deletions": pending,
        }));
    }
    Ok(Json(json!({ "items": items })))
}

pub async fn inbound_detail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let (job, opts) = inbound_job(&state, id)?;
    let devices = state.store.list_inbound_devices(id)?;
    let failures = state.store.list_inbound_failures(id, false)?;
    let deletions = state.store.list_tombstones(id, None, 200)?;
    let last = state.store.list_runs(Some(id), 1)?.into_iter().next();
    let stats = last
        .as_ref()
        .and_then(|r| r.stats_json.as_deref())
        .and_then(|s| serde_json::from_str::<Value>(s).ok());

    let mut errors = std::collections::HashMap::new();
    for f in &failures {
        if let Some(name) = crate::model::device_of(&f.rel) {
            let counts = errors.entry(name).or_insert((0usize, 0usize));
            counts.0 += 1;
            counts.1 += usize::from(f.quarantined);
        }
    }
    let device_views: Vec<Value> = devices
        .iter()
        .map(|d| {
            let (failed, isolated) = errors.get(d.name.as_str()).copied().unwrap_or_default();
            json!({
                "name": d.name,
                "trusted": d.trusted,
                "note": d.note,
                "first_seen": fmt_ts(d.created_at),
                "last_seen": fmt_ts_opt(d.last_seen_at),
                "last_success": fmt_ts_opt(d.last_success_at),
                "receipts_enabled": d.receipts_enabled,
                "failed": failed,
                "isolated": isolated,
            })
        })
        .collect();
    let failure_views: Vec<Value> = failures
        .iter()
        .map(|f| {
            json!({
                "rel": f.rel,
                "device": crate::model::device_of(&f.rel),
                "attempts": f.attempts,
                "quarantined": f.quarantined,
                "size": f.last_size,
                "last_error": f.last_error,
                "first_failed": fmt_ts(f.first_failed_at),
                "last_failed": fmt_ts(f.last_failed_at),
            })
        })
        .collect();
    let deletion_views: Vec<Value> = deletions
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "rel": d.rel,
                "device": d.device,
                "source": d.source,
                "status": d.status,
                "reason": d.reason,
                "created": fmt_ts(d.created_at),
                "updated": fmt_ts(d.updated_at),
            })
        })
        .collect();

    Ok(Json(json!({
        "job": {
            "id": job.id,
            "name": job.name,
            "enabled": job.enabled,
            "source": opts.source,
            "queue": crate::jobs::inbound::queue_subdir_of(&opts.source,
                &state.store.inbound_source().map(|s| s.path).unwrap_or_default()),
            "remote_dir": job.remote_dir,
            "cron": job.cron,
            "destination_id": job.destination_id,
            "exclude": opts.exclude,
            "options": opts.inbound.map(|i| json!({
                "isolate_after": i.isolate_after,
                "budget_bytes": i.budget_bytes,
                "reserve_bytes": i.reserve_bytes,
                "pressure_batch": i.pressure_batch,
            })),
        },
        "running": state.runner.is_active(job.id).await,
        "last_run": last.map(|r| run_view(&r, Some(&job.name))),
        "stats": stats,
        "devices": device_views,
        "failures": failure_views,
        "deletions": deletion_views,
    })))
}

#[derive(Deserialize)]
pub struct RelsInput {
    #[serde(default)]
    rels: Vec<String>,
}

pub async fn inbound_release_failures(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<RelsInput>,
) -> ApiResult<Json<Value>> {
    inbound_job(&state, id)?;
    let mut released = 0usize;
    for rel in &input.rels {
        if !mirror::is_safe_rel(rel) {
            return Err(ApiError(format!("路径不合法: {rel}")));
        }
        // 失败记录删掉就等于「从未失败过」：下一轮会重新尝试这个文件。
        state.store.clear_inbound_failure(id, rel)?;
        released += 1;
    }
    Ok(Json(json!({ "ok": true, "released": released })))
}

#[derive(Deserialize)]
pub struct IdsInput {
    #[serde(default)]
    ids: Vec<i64>,
}

pub async fn inbound_confirm_deletions(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<IdsInput>,
) -> ApiResult<Json<Value>> {
    inbound_job(&state, id)?;
    let mut confirmed = 0usize;
    for entry_id in input.ids {
        if state.store.review_tombstone(id, entry_id, true)? {
            confirmed += 1;
        }
    }
    Ok(Json(json!({ "ok": true, "confirmed": confirmed })))
}

pub async fn inbound_reject_deletions(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<IdsInput>,
) -> ApiResult<Json<Value>> {
    inbound_job(&state, id)?;
    let mut rejected = 0usize;
    for entry_id in input.ids {
        if state.store.review_tombstone(id, entry_id, false)? {
            rejected += 1;
        }
    }
    Ok(Json(json!({ "ok": true, "rejected": rejected })))
}

#[derive(Deserialize)]
pub struct DevicesInput {
    #[serde(default)]
    names: Vec<String>,
    #[serde(default = "default_true_fn")]
    trusted: bool,
}

fn default_true_fn() -> bool {
    true
}

pub async fn inbound_trust_devices(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<DevicesInput>,
) -> ApiResult<Json<Value>> {
    inbound_job(&state, id)?;
    let mut changed = 0usize;
    for name in &input.names {
        let name = name.trim();
        if name.is_empty() || name.contains('/') || name.contains("..") {
            return Err(ApiError(format!("设备名不合法: {name}")));
        }
        // 删除授权与只读回执独立，撤销授权保留设备历史。
        state.store.set_inbound_device_trusted(id, name, input.trusted)?;
        changed += 1;
    }
    Ok(Json(json!({ "ok": true, "changed": changed })))
}

#[derive(Deserialize)]
pub struct ReceiptAccess {
    device: String,
    token: Option<String>,
}

/// 密钥由管理员的浏览器生成，服务端只接收、加密保存，绝不回显。
pub async fn set_device_receipt(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<ReceiptAccess>,
) -> ApiResult<Json<Value>> {
    inbound_job(&state, id)?;
    crate::jobs::inbound::validate_device_name(&input.device)?;
    let sealed = match input.token {
        Some(token) if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Some(state.sealer.seal(&token)?)
        }
        Some(_) => return Err(ApiError("回执密钥格式无效".into())),
        None => None,
    };
    state.store.set_receipt_secret(id, &input.device, sealed.as_deref())?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
pub struct ReceiptQuery {
    device: String,
    files: Vec<crate::model::ReceiptFile>,
}

fn valid_receipt_query(query: &ReceiptQuery) -> bool {
    crate::jobs::inbound::validate_device_name(&query.device).is_ok()
        && (1..=256).contains(&query.files.len())
        && query.files.iter().all(|f| {
            f.size >= 0 && f.rel.len() <= 4096 && mirror::is_safe_rel(&f.rel)
                && !f.rel.contains(char::is_control)
        })
}

pub async fn device_receipts(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(query): Json<ReceiptQuery>,
) -> Result<Json<Value>, StatusCode> {
    if !valid_receipt_query(&query) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let token = headers.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .filter(|s| s.len() == 64)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let expected = state.store.receipt_secret(id, &query.device)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .and_then(|s| state.sealer.open(&s).ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if expected.len() != token.len() || expected.bytes().zip(token.bytes())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b)) != 0 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let (job, _) = inbound_job(&state, id).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let states = state.store.receipt_states(id, &query.device, &job.remote_dir, &query.files)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({"states": states})))
}

// ---------- 多根目录：客户端转移脚本 ----------

#[derive(Deserialize)]
pub struct InboundPlanInput {
    // 旧调用方不传系统时继续返回原来的 sh 命令块。
    platform: Option<String>,
    minutes: Option<u32>,
    /// 设备名（共享队列下的第一层目录）
    device: String,
    /// 客户端上队列子目录的挂载点，例如 /mnt/quantumark-inbox
    #[serde(default)]
    mount: Option<String>,
    /// 一行一个源目录的绝对路径
    #[serde(default)]
    sources: Vec<String>,
}

/// 生成独立设备脚本，未指定平台时兼容原 sh 命令块。
///
/// 只读 Store 与纯函数：**绝不调用 `Destination`**（入站页面的硬约束），也不落库——
/// 客户端路径进 options 后会被 manifest 原样同步到云端。脚本只供当前请求下载。
pub async fn inbound_plan(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<InboundPlanInput>,
) -> ApiResult<Json<Value>> {
    use crate::jobs::inbound as plan;

    let (job, opts) = inbound_job(&state, id)?;
    let device = input.device.trim().to_string();
    plan::validate_device_name(&device).map_err(ApiError)?;

    let windows = match input.platform.as_deref() {
        Some("windows") => true,
        Some("linux" | "macos") | None => false,
        _ => return Err(ApiError("请选择支持的操作系统".into())),
    };
    let minutes = input.minutes.unwrap_or(30);
    if !matches!(minutes, 15 | 30 | 60 | 120) {
        return Err(ApiError("推送周期无效".into()));
    }
    let raw = input.mount.as_deref().unwrap_or("").trim();
    let mount = if windows {
        plan::windows_share(raw).map_err(ApiError)?
    } else if raw.is_empty() && input.platform.is_none() {
        plan::DEFAULT_PLAN_MOUNT.to_string()
    } else {
        plan::normalize_mount_input(raw).map_err(ApiError)?
    };

    // 按行号报错，错误信息不回显路径本身（客户端绝对路径不进日志、不回显）。
    let mut parsed: Vec<(usize, String)> = Vec::with_capacity(input.sources.len());
    for (idx, raw) in input.sources.iter().enumerate() {
        let line = idx + 1;
        if raw.trim().is_empty() {
            continue;
        }
        let normalized = if windows {
            plan::windows_source(raw)
        } else {
            plan::normalize_source_input(raw)
        }
        .map_err(|e| ApiError(format!("第 {line} 行：{e}")))?;
        parsed.push((line, normalized));
    }
    if parsed.is_empty() {
        return Err(ApiError("至少填一个源目录".into()));
    }
    let subdirs = plan::check_sources(&parsed).map_err(ApiError)?;

    // 队列子目录：<全局投递目录>/<队列子目录> 里的那一段，取不到时回退到 basename。
    let global_path = state
        .store
        .inbound_source()
        .map(|s| s.path)
        .unwrap_or_default();
    let queue_subdir = plan::queue_subdir_of(&opts.source, &global_path);

    if !mirror::is_safe_rel(&queue_subdir) || queue_subdir.contains(':') || queue_subdir.chars().any(char::is_control) {
        return Err(ApiError("共享子目录不合法".into()));
    }
    let commands: Vec<Value> = parsed
        .iter()
        .zip(subdirs.iter())
        .map(|((_, src), subdir)| {
            let (source, dest) = if windows {
                let path = format!("{}:{}", &src[1..2], &src[2..]).replace('/', "\\");
                (path, format!("{mount}/{queue_subdir}/{device}/{subdir}").replace('/', "\\"))
            } else {
                (src.clone(), format!("{mount}/{queue_subdir}/{device}/{subdir}"))
            };
            json!({
                "src": source,
                "subdir": subdir,
                "local_dest": dest,
                "remote_prefix": plan::planned_prefix(&job.remote_dir, &device, subdir),
            })
        })
        .collect();

    let mut warnings: Vec<String> = Vec::new();
    let devices = state.store.list_inbound_devices(id)?;
    match devices
        .iter()
        .find(|d| d.name.eq_ignore_ascii_case(&device))
    {
        Some(d) if d.name != device => {
            warnings.push(format!(
                "设备名大小写不一致：已登记的是「{}」。继续用「{device}」会当成另一台设备。",
                d.name
            ));
        }
        Some(d) if d.trusted => {}
        Some(_) => warnings
            .push("这台设备还没有确认：它写的 .qm-delete 会进「待确认」，需要人工放行。".into()),
        None => warnings.push(
            "这台设备还没有登记：首次推送会自动登记，但删除标记需要人工确认后才生效。".into(),
        ),
    }

    // 旧布局迁移提示：索引里若有不属于 <设备>/<子目录> 前缀的路径，说明之前用过别的布局。
    // 入站任务不做同步删除、也不认领，旧云端对象会一直留着；更危险的是同 rel 的新文件可能
    // 被当成「已在云端」而跳过上传，同时本地副本被删。
    let new_prefixes: Vec<String> = subdirs.iter().map(|s| format!("{device}/{s}/")).collect();
    let index = state.store.load_files(id)?;
    let stale = index.iter().any(|row| {
        row.rel.starts_with(&format!("{device}/"))
            && !new_prefixes.iter().any(|p| row.rel.starts_with(p))
    });
    if stale {
        warnings.push(
            "这个设备之前用过别的目录布局。旧布局的云端路径不会自动删除；确认清理后请点\
             「重置索引」，否则同 rel 同大小同 mtime 的新文件会被当成已在云端而跳过上传，\
             本地副本随后被删掉。"
                .into(),
        );
    }

    if !opts.exclude.is_empty() {
        for (subdir, (line, _)) in subdirs.iter().zip(parsed.iter()) {
            let hits = plan::excluded_segments(subdir, &opts.exclude);
            if !hits.is_empty() {
                warnings.push(format!(
                    "第 {line} 行的路径里有命中排除规则的名字（{}）：这些真实文件会被服务端跳过。",
                    hits.join("、")
                ));
            }
        }
    }

    let script = if input.platform.is_some() {
        let sources: Vec<Value> = commands.iter().map(|c| json!({
            "src": c["src"], "subdir": c["subdir"]
        })).collect();
        plan::device_script(windows, &json!({
            "key": format!("{id}-{device}"), "device": device, "queue": queue_subdir,
            "mount": mount, "minutes": minutes, "sources": sources,
        }))
    } else {
        plan::render_script(
            &queue_subdir,
            &device,
            &mount,
            &parsed.iter().map(|(_, s)| s.clone()).collect::<Vec<_>>(),
            &chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
        )
        .map_err(ApiError)?
    };

    Ok(Json(json!({
        "queue_subdir": queue_subdir,
        "queue_source": opts.source,
        "device": device,
        "mount": mount,
        "commands": commands,
        "script": script,
        "warnings": warnings,
    })))
}

// ---------- 运行记录 ----------

#[derive(Deserialize)]
pub struct RunsQuery {
    #[serde(default)]
    job_id: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
}

pub async fn list_runs(
    State(state): State<Arc<AppState>>,
    Query(q): Query<RunsQuery>,
) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let runs = state.store.list_runs(q.job_id, limit)?;
    let jobs = state.store.list_jobs()?;
    let items: Vec<Value> = runs
        .iter()
        .map(|r| {
            let name = jobs
                .iter()
                .find(|j| j.id == r.job_id)
                .map(|j| j.name.clone());
            run_view(r, name.as_deref())
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

pub async fn get_run(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let run = state
        .store
        .run_by_id(id)?
        .ok_or_else(|| ApiError("运行记录不存在".into()))?;
    let job = state.store.get_job(run.job_id)?;
    Ok(Json(run_view(&run, job.as_ref().map(|j| j.name.as_str()))))
}

#[derive(Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    offset: u64,
}

pub async fn run_log(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(q): Query<LogQuery>,
) -> ApiResult<Json<Value>> {
    let run = state
        .store
        .run_by_id(id)?
        .ok_or_else(|| ApiError("运行记录不存在".into()))?;
    let Some(path) = run.log_path else {
        return Ok(Json(json!({ "text": "", "offset": 0, "eof": true })));
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => {
            return Ok(Json(json!({ "text": "", "offset": 0, "eof": true })));
        }
    };
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let mut offset = q.offset.min(len);
    if offset > len {
        offset = 0;
    }
    use tokio::io::AsyncSeekExt;
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| ApiError(e.to_string()))?;
    let mut buf = Vec::new();
    // 每次最多读 128 KiB，避免大日志把页面卡住
    (&mut file)
        .take(128 * 1024)
        .read_to_end(&mut buf)
        .await
        .map_err(|e| ApiError(e.to_string()))?;
    let text = String::from_utf8_lossy(&buf).to_string();
    let new_offset = offset + buf.len() as u64;
    Ok(Json(json!({
        "text": text,
        "offset": new_offset,
        "eof": new_offset >= len,
    })))
}

// ---------- 设置 ----------

pub async fn get_policy(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(state.store.policy())))
}

pub async fn set_policy(
    State(state): State<Arc<AppState>>,
    Json(policy): Json<Policy>,
) -> ApiResult<Json<Value>> {
    if policy.poll_ms < 1000 {
        return Err(ApiError(
            "轮询间隔最小 1 秒（再小没有意义还会增加负担）".into(),
        ));
    }
    if policy.max_failures == 0 {
        return Err(ApiError("连续失败阈值至少 1".into()));
    }
    if policy.upload_batch == 0 || policy.upload_batch > 512 {
        return Err(ApiError("每批上传文件数要在 1~512 之间".into()));
    }
    if policy.rpc_concurrency == 0 || policy.rpc_concurrency > 64 {
        return Err(ApiError("CD2 调用并发数要在 1~64 之间".into()));
    }
    if policy.upload_timeout_minutes == 0 || policy.upload_timeout_minutes > 1440 {
        return Err(ApiError("单个文件上传超时要在 1~1440 分钟之间".into()));
    }
    state.store.set_policy(&policy)?;
    Ok(Json(json!({ "ok": true })))
}

/// 生成 age 密钥对：私钥只在这里返回一次，不落库。
pub async fn age_keygen() -> ApiResult<Json<Value>> {
    let output = tokio::process::Command::new("age-keygen")
        .output()
        .await
        .map_err(|e| ApiError(format!("运行 age-keygen 失败（容器里可能没装 age）: {e}")))?;
    if !output.status.success() {
        return Err(ApiError(format!(
            "age-keygen 失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let identity = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let recipient = String::from_utf8_lossy(&output.stderr)
        .lines()
        .find_map(|l| l.split("Public key:").nth(1).map(|s| s.trim().to_string()))
        .ok_or_else(|| ApiError("没能解析出 age 公钥".into()))?;
    Ok(Json(json!({
        "identity": identity,
        "recipient": recipient,
        "hint": "私钥只显示这一次，请立刻保存到安全的地方；容器里不保存私钥",
    })))
}

// ---------- 本地目录浏览 ----------

#[derive(Deserialize)]
pub struct BrowseQuery {
    #[serde(default)]
    path: Option<String>,
    /// 恢复页优先定位到可写目录
    #[serde(default)]
    prefer_writable: Option<bool>,
}

pub async fn browse_local(Query(q): Query<BrowseQuery>) -> ApiResult<Json<Value>> {
    let shortcuts = detect_local_shortcuts();
    let fallback = if q.prefer_writable.unwrap_or(false) {
        shortcuts
            .iter()
            .find(|s| s.writable)
            .map(|s| s.path.as_str())
            .or_else(|| {
                ["/restore", "/upload", "/host", "/mnt/source", "/"]
                    .into_iter()
                    .find(|p| std::path::Path::new(p).is_dir())
            })
            .unwrap_or("/")
    } else {
        ["/host", "/mnt/source", "/"]
            .into_iter()
            .find(|p| std::path::Path::new(p).is_dir())
            .unwrap_or("/")
    };
    let root = q
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    let root = std::path::PathBuf::from(root);
    if !root.is_dir() {
        return Err(ApiError(format!("目录不存在: {}", root.display())));
    }
    let mut dirs = Vec::new();
    let mut files = 0u64;
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => dirs.push(json!({
                    "name": entry.file_name().to_string_lossy().to_string(),
                    "path": path.to_string_lossy().to_string(),
                })),
                Ok(t) if t.is_file() => files += 1,
                _ => {}
            }
        }
    }
    dirs.sort_by_key(|v| v["name"].as_str().unwrap_or("").to_string());
    let root_str = root.to_string_lossy().to_string();
    let wcheck = check_dir_writable(&root_str);
    Ok(Json(json!({
        "path": root_str,
        "parent": root.parent().map(|p| p.to_string_lossy().to_string()),
        "dirs": dirs,
        "file_count": files,
        "writable": wcheck.writable,
        "writable_reason": wcheck.reason,
        "shortcuts": shortcuts,
    })))
}

// ---------- 清单同步与灾难恢复 ----------

/// 手动立即把指定目的地的脱敏配置清单同步到云端 `<root>/quantumark/config/quantumark-manifest.json`。
pub async fn sync_destination_manifest(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let dest = destination_for(&state, id).await?;
    let out = manifest::sync_to_destination(&state.store, &dest, id, true)
        .await
        .map_err(|e| ApiError(e.to_string()))?;
    Ok(Json(json!({
        "ok": true,
        "remote_path": out.record.remote_path,
        "synced_at": out.record.synced_at,
        "synced_at_text": fmt_ts(out.record.synced_at),
        "warning": out.warning,
        "cleanup_hint": out.record.cleanup_hint,
    })))
}

#[derive(Deserialize)]
pub struct CloudConnInput {
    #[serde(default)]
    destination_id: Option<i64>,
    #[serde(default)]
    address: String,
    #[serde(default)]
    root: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

fn resolve_cloud_conn(
    state: &AppState,
    input: &CloudConnInput,
) -> ApiResult<(String, String, DestSecret)> {
    if let Some(id) = input.destination_id {
        let row = state
            .store
            .get_destination(id)?
            .ok_or_else(|| ApiError("目的地不存在".into()))?;
        let cfg = row.config().map_err(ApiError)?;
        let secret = decrypt_secret(&state.sealer, &row)?;
        let address = if input.address.trim().is_empty() {
            cfg.address
        } else {
            crate::cd2::client::normalize_address(&input.address)
        };
        let root = if input.root.trim().is_empty() {
            cfg.root
        } else {
            input.root.trim().trim_end_matches('/').to_string()
        };
        return Ok((address, root, secret));
    }
    let address = crate::cd2::client::normalize_address(&input.address);
    if address.len() < 10 || (!address.starts_with("http://") && !address.starts_with("https://")) {
        return Err(ApiError(
            "CD2 地址格式不对，例如 http://192.168.8.114:19798".into(),
        ));
    }
    let root = input.root.trim().trim_end_matches('/').to_string();
    if !root.starts_with('/') || root.len() < 2 {
        return Err(ApiError("根路径要以 / 开头，例如 /115open".into()));
    }
    let secret = build_secret(&DestInput {
        name: String::new(),
        address: address.clone(),
        root: root.clone(),
        token: input.token.clone(),
        user: input.user.clone(),
        password: input.password.clone(),
    })
    .map_err(ApiError)?
    .ok_or_else(|| ApiError("请填写 CD2 的 API Token 或账号密码".into()))?;
    Ok((address, root, secret))
}

/// 连接云盘并扫描配置清单与各任务可恢复版本。
pub async fn restore_inspect(
    State(state): State<Arc<AppState>>,
    Json(input): Json<CloudConnInput>,
) -> ApiResult<Json<Value>> {
    let (address, root, secret) = resolve_cloud_conn(&state, &input)?;
    let policy = state.store.policy();
    let dest = Cd2Destination::new(&address, secret, &root, &policy)
        .map_err(|e| ApiError(e.to_string()))?;

    let report = dest.probe().await.map_err(|e| ApiError(e.to_string()))?;
    if !report.root_exists {
        return Err(ApiError(format!(
            "云端根路径 {} 不存在或不是目录，请核对 CD2 根路径",
            report.root_path
        )));
    }
    let missing_restore_permissions: Vec<String> = report
        .permissions
        .as_ref()
        .map(|p| {
            p.missing_for_restore()
                .into_iter()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let lookup = match manifest::discover_manifest(&dest, &root).await {
        Ok(l) => l,
        Err(e @ (crate::destination::DestError::RiskControl(_) | crate::destination::DestError::Permission(_))) => {
            return Err(ApiError(format!("读取云端配置清单失败: {e}")));
        }
        Err(e) => manifest::ManifestLookup {
            manifest: None,
            path: manifest::manifest_path(&root),
            source: "none",
            checked: vec![manifest::manifest_path(&root), manifest::legacy_manifest_path(&root)],
            error: Some(format!("读取云端配置清单失败: {e}")),
            legacy_hit: false,
        },
    };
    let manifest = lookup.manifest.clone();

    // 恢复落点推荐要避开「上传后删本地」任务的源目录（投递队列），否则恢复出来的
    // 文件下一轮会被传走并删掉。
    let local_avoid = restore_avoid_dirs(&state);
    let mut inspected_jobs = Vec::new();
    let mut scan_aborted = false;
    let mut scan_error: Option<String> = None;
    if let Some(m) = &manifest {
        let list_gap = policy.list_gap_ms.min(1000);
        'jobs: for job in &m.jobs {
            let covers_reserved = manifest::covers_reserved_subtree(&root, &job.remote_dir);
            let mut job_err: Option<String> = None;
            match job.kind.as_str() {
                "mirror" => {
                    let orig = job.options["source"].as_str().unwrap_or("");
                    let (suggested, wcheck, note) = suggest_target_dir(orig, &job.name, &local_avoid);
                    let remote_exists = match dest.stat(&job.remote_dir).await {
                        Ok(Some(e)) => Some(e.is_dir),
                        Ok(None) | Err(crate::destination::DestError::NotFound(_)) => Some(false),
                        Err(crate::destination::DestError::RiskControl(m)) => {
                            scan_aborted = true;
                            scan_error = Some(format!("{}: 检查云端目录遇风控/限流: {m}", job.name));
                            break 'jobs;
                        }
                        Err(e) => {
                            job_err = Some(format!("检查云端目录失败: {e}"));
                            None
                        }
                    };
                    let mut item = json!({
                        "job": job,
                        "mode": "mirror",
                        "remote_exists": remote_exists,
                        "suggested_target_dir": suggested,
                        "target_writable": wcheck,
                        "target_note": note,
                    });
                    attach_scan_error(&mut item, job_err);
                    inspected_jobs.push(item);
                }
                "archive" => {
                    let orig = job.options["source"].as_str().unwrap_or("");
                    let (suggested, wcheck, note) = suggest_target_dir(orig, &job.name, &local_avoid);
                    let versions = match scan_archive_versions(&dest, &job.remote_dir).await {
                        Ok(v) => Some(v),
                        Err(crate::destination::DestError::RiskControl(m)) => {
                            scan_aborted = true;
                            scan_error = Some(format!("{}: 扫描归档版本遇风控/限流: {m}", job.name));
                            break 'jobs;
                        }
                        Err(e) => {
                            job_err = Some(format!("扫描归档版本失败: {e}"));
                            None
                        }
                    };
                    let remote_exists = versions.as_ref().map(|v| !v.is_empty());
                    let mut item = json!({
                        "job": job,
                        "mode": "archive",
                        "remote_exists": remote_exists,
                        "versions": versions.unwrap_or_default(),
                        "suggested_target_dir": suggested,
                        "target_writable": wcheck,
                        "target_note": note,
                    });
                    attach_scan_error(&mut item, job_err);
                    inspected_jobs.push(item);
                }
                "mysql" => {
                    let mode = job.options["mode"].as_str().unwrap_or("dump");
                    if mode == "dump" {
                        let databases = match scan_mysql_dump_versions(&dest, &job.remote_dir, list_gap, covers_reserved).await {
                            Ok(d) => Some(d),
                            Err(crate::destination::DestError::RiskControl(m)) => {
                                scan_aborted = true;
                                scan_error = Some(format!("{}: 扫描 MySQL 版本遇风控/限流: {m}", job.name));
                                break 'jobs;
                            }
                            Err(e) => {
                                job_err = Some(format!("扫描 MySQL 版本失败: {e}"));
                                None
                            }
                        };
                        let remote_exists = databases.as_ref().map(|d| !d.is_empty());
                        let mut item = json!({
                            "job": job,
                            "mode": "mysql_dump",
                            "remote_exists": remote_exists,
                            "databases": databases.unwrap_or_default(),
                        });
                        attach_scan_error(&mut item, job_err);
                        inspected_jobs.push(item);
                    } else if mode == "archive" {
                        let orig = job.options["source"].as_str().unwrap_or("");
                        let (suggested, wcheck, note) = suggest_target_dir(orig, &job.name, &local_avoid);
                        let versions = match scan_archive_versions(&dest, &job.remote_dir).await {
                            Ok(v) => Some(v),
                            Err(crate::destination::DestError::RiskControl(m)) => {
                                scan_aborted = true;
                                scan_error = Some(format!("{}: 扫描归档版本遇风控/限流: {m}", job.name));
                                break 'jobs;
                            }
                            Err(e) => {
                                job_err = Some(format!("扫描归档版本失败: {e}"));
                                None
                            }
                        };
                        let remote_exists = versions.as_ref().map(|v| !v.is_empty());
                        let mut item = json!({
                            "job": job,
                            "mode": "mysql_archive",
                            "remote_exists": remote_exists,
                            "versions": versions.unwrap_or_default(),
                            "suggested_target_dir": suggested,
                            "target_writable": wcheck,
                            "target_note": note,
                        });
                        attach_scan_error(&mut item, job_err);
                        inspected_jobs.push(item);
                    } else {
                        let orig = job.options["source"].as_str().unwrap_or("");
                        let (suggested, wcheck, note) = suggest_target_dir(orig, &job.name, &local_avoid);
                        let remote_exists = match dest.stat(&job.remote_dir).await {
                            Ok(Some(e)) => Some(e.is_dir),
                            Ok(None) | Err(crate::destination::DestError::NotFound(_)) => Some(false),
                            Err(crate::destination::DestError::RiskControl(m)) => {
                                scan_aborted = true;
                                scan_error = Some(format!("{}: 检查云端目录遇风控/限流: {m}", job.name));
                                break 'jobs;
                            }
                            Err(e) => {
                                job_err = Some(format!("检查云端目录失败: {e}"));
                                None
                            }
                        };
                        let mut item = json!({
                            "job": job,
                            "mode": "mysql_mirror",
                            "remote_exists": remote_exists,
                            "suggested_target_dir": suggested,
                            "target_writable": wcheck,
                            "target_note": note,
                        });
                        attach_scan_error(&mut item, job_err);
                        inspected_jobs.push(item);
                    }
                }
                _ => {}
            }
        }
    }

    Ok(Json(json!({
        "probe": report,
        "address": address,
        "root": root,
        "missing_restore_permissions": missing_restore_permissions,
        "manifest_found": manifest.is_some(),
        "manifest_path": lookup.path,
        "manifest_source": lookup.source,
        "manifest_checked": lookup.checked,
        "manifest_error": lookup.error,
        "manifest_legacy_hit": lookup.legacy_hit,
        "manifest": manifest,
        "inspected_jobs": inspected_jobs,
        "scan_aborted": scan_aborted,
        "scan_error": scan_error,
        "shortcuts": detect_local_shortcuts(),
    })))
}

fn attach_scan_error(item: &mut Value, err: Option<String>) {
    if let (Some(err), Some(obj)) = (err, item.as_object_mut()) {
        obj.insert("scan_error".to_string(), Value::String(err));
    }
}

#[derive(Deserialize)]
pub struct BrowseRemoteInput {
    #[serde(flatten)]
    conn: CloudConnInput,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    detect_mysql: bool,
}

/// 按需列出单层云端目录（用于无清单或自定义路径恢复）。
pub async fn restore_browse_remote(
    State(state): State<Arc<AppState>>,
    Json(input): Json<BrowseRemoteInput>,
) -> ApiResult<Json<Value>> {
    let (address, root, secret) = resolve_cloud_conn(&state, &input.conn)?;
    let policy = state.store.policy();
    let dest = Cd2Destination::new(&address, secret, &root, &policy)
        .map_err(|e| ApiError(e.to_string()))?;

    let target = input
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| root.clone());
    if !target.starts_with(&root) {
        return Err(ApiError(format!(
            "只能浏览根路径 {root} 之下的目录（当前: {target}）"
        )));
    }

    if input.detect_mysql {
        let dbs = scan_mysql_dump_versions(
            &dest,
            &target,
            policy.list_gap_ms.min(1000),
            manifest::covers_reserved_subtree(&root, &target),
        )
        .await
        .map_err(|e| ApiError(e.to_string()))?;
        return Ok(Json(json!({
            "path": target,
            "databases": dbs,
        })));
    }

    let entries = dest
        .list_dir(&target)
        .await
        .map_err(|e| ApiError(e.to_string()))?;
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for e in entries {
        if !e.is_dir && e.name.ends_with(".bmpart") {
            continue;
        }
        let full = crate::destination::join_path(&target, &e.name);
        if e.is_dir {
            dirs.push(json!({
                "name": e.name,
                "path": full,
                "write_time": e.write_time,
                "write_time_text": e.write_time.map(fmt_ts),
            }));
        } else {
            let kind = if is_archive_filename(&e.name) {
                "archive"
            } else if is_sql_dump_filename(&e.name) {
                "mysql_dump"
            } else {
                "file"
            };
            files.push(json!({
                "name": e.name,
                "path": full,
                "size": e.size,
                "write_time": e.write_time,
                "write_time_text": e.write_time.map(fmt_ts),
                "kind": kind,
                "encrypted": e.name.ends_with(".age"),
                "inferred_db": if kind == "mysql_dump" {
                    restore::infer_db_from_filename(&e.name)
                } else {
                    None
                },
            }));
        }
    }
    dirs.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    files.sort_by(|a, b| b["name"].as_str().cmp(&a["name"].as_str()));

    let parent = if target == root {
        None
    } else {
        let p = crate::destination::split_path(&target).0;
        if p.starts_with(&root) { Some(p) } else { None }
    };

    Ok(Json(json!({
        "path": target,
        "root": root,
        "parent": parent,
        "dirs": dirs,
        "files": files,
    })))
}

#[derive(Deserialize)]
pub struct CheckPathsReq {
    paths: Vec<String>,
}

pub async fn restore_check_path(Json(req): Json<CheckPathsReq>) -> ApiResult<Json<Value>> {
    let checks: Vec<_> = req.paths.iter().map(|p| check_dir_writable(p)).collect();
    Ok(Json(json!({ "checks": checks })))
}

#[derive(Deserialize)]
pub struct TestMysqlReq {
    host: String,
    #[serde(default = "default_mysql_port")]
    port: u16,
    user: String,
    #[serde(default)]
    password: String,
}

fn default_mysql_port() -> u16 {
    3306
}

pub async fn restore_test_mysql(Json(req): Json<TestMysqlReq>) -> ApiResult<Json<Value>> {
    let report = test_mysql_connection(&req.host, req.port, &req.user, &req.password)
        .await
        .map_err(ApiError)?;
    Ok(Json(json!({
        "ok": true,
        "version": report.version,
        "existing_databases": report.existing_databases,
    })))
}

#[derive(Deserialize)]
pub struct ImportConfigInput {
    manifest: Manifest,
    #[serde(default)]
    job_names: Option<Vec<String>>,
    #[serde(default)]
    apply_policy: bool,
    /// 换机迁移：把新导入任务的源目录 / 数据库地址改成新机器上的位置
    #[serde(default)]
    remap: Option<manifest::ImportRemap>,
}

#[derive(Deserialize)]
pub struct RestoreStartReq {
    #[serde(flatten)]
    conn: CloudConnInput,
    #[serde(default)]
    import_config: Option<ImportConfigInput>,
    #[serde(default)]
    items: Vec<RestoreItem>,
    #[serde(default)]
    mysql_password: Option<String>,
    #[serde(default)]
    age_identity: Option<String>,
}

use crate::destination::path_within_root;

/// 「上传后删本地」任务的源目录：恢复落进去会被下一轮任务传走并删除。
///
/// 只收 `delete_local` 为真的任务——普通的镜像/归档任务把数据恢复到自己的源目录
/// 是灾恢的标准用法（恢复完回填索引，下次增量），不能拦。
fn restore_avoid_dirs(state: &AppState) -> Vec<String> {
    let Ok(jobs) = state.store.list_jobs() else {
        return Vec::new();
    };
    jobs.iter()
        .filter_map(|job| {
            let options: serde_json::Value = serde_json::from_str(&job.options_json).ok()?;
            if !options.get("delete_local")?.as_bool()? {
                return None;
            }
            restore::source_of(&options)
        })
        .collect()
}

pub async fn restore_start(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RestoreStartReq>,
) -> ApiResult<Json<Value>> {
    let (address, root, secret) = resolve_cloud_conn(&state, &req.conn)?;
    if req.import_config.is_none() && req.items.is_empty() {
        return Err(ApiError(
            "请至少勾选「还原任务配置」或 1 个要恢复的数据项".into(),
        ));
    }
    if let Some(remap) = req.import_config.as_ref().and_then(|c| c.remap.as_ref()) {
        manifest::validate_remap(remap).map_err(ApiError)?;
    }

    // 预检所有恢复项，尽早把路径越界、只读目录、缺失私钥、库名非法拦在入队前
    let avoid_dirs = restore_avoid_dirs(&state);
    let mut needs_age = false;
    for item in &req.items {
        if item.needs_age_key() {
            needs_age = true;
        }
        match item {
            RestoreItem::Mirror {
                label,
                remote_dir,
                subdir,
                target_dir,
                ..
            } => {
                if !path_within_root(remote_dir, &root) {
                    return Err(ApiError(format!(
                        "{label}: 远端目录 {remote_dir} 不在根路径 {root} 之下"
                    )));
                }
                if let Some(sub) = subdir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if !crate::jobs::mirror::is_safe_rel(sub) {
                        return Err(ApiError(format!("{label}: 子目录 {sub} 不合法")));
                    }
                }
                if restore::is_inside_any(target_dir, &avoid_dirs) {
                    return Err(ApiError(format!(
                        "{label}: 目标目录 {target_dir} 位于「上传后删本地」任务的源目录内。\
                         恢复出来的文件下一轮会被上传并从本地删除，请改选其它目录"
                    )));
                }
                let w = check_dir_writable(target_dir);
                if !w.writable {
                    return Err(ApiError(format!(
                        "{label}: 目标目录 {} 不可写（{}）",
                        target_dir,
                        w.reason
                            .unwrap_or_else(|| "请改选可写目录或调整容器挂载".into())
                    )));
                }
            }
            RestoreItem::Archive {
                label,
                remote_file,
                target_dir,
                ..
            } => {
                if !path_within_root(remote_file, &root) {
                    return Err(ApiError(format!(
                        "{label}: 远端归档 {remote_file} 不在根路径 {root} 之下"
                    )));
                }
                if restore::is_inside_any(target_dir, &avoid_dirs) {
                    return Err(ApiError(format!(
                        "{label}: 目标目录 {target_dir} 位于「上传后删本地」任务的源目录内。\
                         解出来的文件下一轮会被上传并从本地删除，请改选其它目录"
                    )));
                }
                let w = check_dir_writable(target_dir);
                if !w.writable {
                    return Err(ApiError(format!(
                        "{label}: 目标目录 {} 不可写（{}）",
                        target_dir,
                        w.reason
                            .unwrap_or_else(|| "请改选可写目录或调整容器挂载".into())
                    )));
                }
            }
            RestoreItem::MysqlDump {
                label,
                remote_file,
                host,
                user,
                database,
                ..
            } => {
                if !path_within_root(remote_file, &root) {
                    return Err(ApiError(format!(
                        "{label}: 远端转储 {remote_file} 不在根路径 {root} 之下"
                    )));
                }
                if host.trim().is_empty() || user.trim().is_empty() {
                    return Err(ApiError(format!("{label}: 请填写目标 MySQL 地址和用户名")));
                }
                if !crate::jobs::mysql::valid_db_name(database.trim()) {
                    return Err(ApiError(format!("{label}: 目标数据库名不合法: {database}")));
                }
            }
        }
    }

    if needs_age {
        let key = req
            .age_identity
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApiError("选中了 .age 加密备份，请填写对应的 age 私钥后再开始恢复".into())
            })?;
        if !key
            .lines()
            .any(|l| l.trim().starts_with("AGE-SECRET-KEY-1"))
        {
            return Err(ApiError(
                "age 私钥格式不正确（应包含 AGE-SECRET-KEY-1... 行）".into(),
            ));
        }
    }

    let plan = RestorePlan {
        address,
        root,
        secret,
        import_config: req.import_config.map(|c| ImportConfigPlan {
            manifest: c.manifest,
            job_names: c.job_names,
            apply_policy: c.apply_policy,
            remap: c.remap,
        }),
        items: req.items,
        mysql_password: req.mysql_password,
        age_identity: req.age_identity,
    };

    let id = state.runner.enqueue_restore(plan).await.map_err(ApiError)?;
    Ok(Json(json!({ "id": id })))
}

async fn restore_view(state: &AppState, r: &RestoreRow) -> Value {
    let active = state.runner.is_restore_active(r.id).await;
    json!({
        "id": r.id,
        "status": r.status,
        "active": active,
        "summary": serde_json::from_str::<Value>(&r.summary_json).unwrap_or(Value::Null),
        "started_at": r.started_at,
        "started_at_text": fmt_ts(r.started_at),
        "finished_at": r.finished_at,
        "finished_at_text": r.finished_at.map(fmt_ts),
        "stats": r.stats_json.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()),
        "error": r.error,
    })
}

/// 复核一个已还原任务的待确认项（后端权威判断，供「核对后一键启用」使用）：
/// - 任务必须仍处于停用状态；
/// - 文件类任务的源目录必须在本机存在；
/// - 连库导出任务必须已保存数据库密码；
/// - 远端目录必须仍在目的地根路径之下（且不在保留目录内）。
fn recheck_restored_job(state: &AppState, job_id: i64) -> Result<(Value, Vec<String>), String> {
    let Some(job) = state.store.get_job(job_id)? else {
        return Err("任务已不存在".to_string());
    };
    let options: Value =
        serde_json::from_str(&job.options_json).unwrap_or(Value::Null);
    let mut reasons: Vec<String> = Vec::new();
    let is_mysql_dump = job.kind == "mysql"
        && options
            .get("mode")
            .and_then(Value::as_str)
            .map(|m| m.trim().is_empty() || m.eq_ignore_ascii_case("dump"))
            .unwrap_or(true);
    if is_mysql_dump && job.secret_sealed.is_none() {
        reasons.push("连库导出任务缺少数据库密码，请先在任务编辑页填写".to_string());
    }
    // 文件类任务的源目录必须存在
    let file_based = matches!(job.kind.as_str(), "mirror" | "archive")
        || (job.kind == "mysql" && !is_mysql_dump);
    if file_based {
        if let Some(src) = options.get("source").and_then(Value::as_str) {
            if !std::path::Path::new(src).is_dir() {
                reasons.push(format!("源目录 {src} 在本机不存在，请先修改源目录"));
            }
        }
    }
    // 远端目录必须在目的地根路径下、且不在保留目录内
    if let Some(dest) = state.store.get_destination(job.destination_id)? {
        if let Ok(cfg) = dest.config() {
            if !path_within_root(&job.remote_dir, &cfg.root) {
                reasons.push(format!(
                    "远端目录 {} 不在根路径 {} 之下，请先把任务远端目录改到新根路径下",
                    job.remote_dir, cfg.root
                ));
            } else if manifest::is_reserved_path(&cfg.root, &job.remote_dir) {
                reasons.push(format!(
                    "远端目录 {} 位于 QuantumArk 保留目录下，请改到其它目录",
                    job.remote_dir
                ));
            }
        }
    }
    let view = json!({
        "id": job.id,
        "name": job.name,
        "enabled": job.enabled,
        "kind": job.kind,
        "remote_dir": job.remote_dir,
        "reasons": reasons,
        "can_enable": reasons.is_empty() && !job.enabled,
    });
    Ok((view, reasons))
}

/// 恢复记录完成后：列出本次实际创建的任务及其复核结果，供「核对后一键启用」。
pub async fn restore_enable_candidates(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let row = state
        .store
        .restore_by_id(id)?
        .ok_or_else(|| ApiError("恢复记录不存在".into()))?;
    let stats: crate::model::RestoreStats = row
        .stats_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let cooldown = crate::runner::get_cooldown(&state.store).filter(|t| *t > crate::store::now());
    let mut items = Vec::new();
    for job_id in &stats.imported_job_ids {
        match recheck_restored_job(&state, *job_id) {
            Ok((view, _)) => items.push(view),
            Err(e) => items.push(json!({
                "id": job_id,
                "name": format!("任务 #{job_id}"),
                "can_enable": false,
                "reasons": [e],
            })),
        }
    }
    Ok(Json(json!({
        "restore_id": id,
        "status": row.status,
        "cooldown_until": cooldown.map(fmt_ts),
        "jobs": items,
        "attention": stats.attention,
    })))
}

#[derive(Deserialize)]
pub struct EnableRestoredInput {
    job_ids: Vec<i64>,
}

/// 「核对后一键启用已还原任务」：只允许启用**本次恢复记录实际创建**、且复核无待确认项的任务；
/// 只改启用状态，不触发立即运行；备份队列在冷却期时拒绝（与定时/手动运行语义一致）。
pub async fn enable_restored_jobs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<EnableRestoredInput>,
) -> ApiResult<Json<Value>> {
    let row = state
        .store
        .restore_by_id(id)?
        .ok_or_else(|| ApiError("恢复记录不存在".into()))?;
    let stats: crate::model::RestoreStats = row
        .stats_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    if let Some(until) = crate::runner::get_cooldown(&state.store) {
        if until > crate::store::now() {
            return Err(ApiError(format!(
                "系统正处于风控冷却期（到 {}），暂时不能启用任务",
                fmt_ts(until)
            )));
        }
    }
    let mut enabled: Vec<i64> = Vec::new();
    let mut refused: Vec<Value> = Vec::new();
    for job_id in &input.job_ids {
        if !stats.imported_job_ids.contains(job_id) {
            refused.push(json!({"id": job_id, "reason": "不是本次恢复创建的任务"}));
            continue;
        }
        let (view, reasons) = recheck_restored_job(&state, *job_id).map_err(ApiError)?;
        let already = view["enabled"].as_bool().unwrap_or(false);
        if already {
            continue;
        }
        if !reasons.is_empty() {
            refused.push(json!({"id": job_id, "name": view["name"], "reasons": reasons}));
            continue;
        }
        if state.runner.is_active(*job_id).await {
            refused.push(json!({"id": job_id, "name": view["name"], "reasons": ["任务正在运行或排队中"]}));
            continue;
        }
        state.store.set_job_enabled(*job_id, true)?;
        enabled.push(*job_id);
    }
    Ok(Json(json!({
        "ok": true,
        "enabled": enabled,
        "refused": refused,
    })))
}

#[derive(Deserialize)]
pub struct RestoresQuery {
    #[serde(default)]
    limit: Option<i64>,
}

pub async fn list_restores(
    State(state): State<Arc<AppState>>,
    Query(q): Query<RestoresQuery>,
) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(30).clamp(1, 200);
    let rows = state.store.list_restores(limit)?;
    let mut items = Vec::with_capacity(rows.len());
    for r in &rows {
        items.push(restore_view(&state, r).await);
    }
    Ok(Json(json!({ "items": items })))
}

pub async fn get_restore(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let row = state
        .store
        .restore_by_id(id)?
        .ok_or_else(|| ApiError("恢复记录不存在".into()))?;
    Ok(Json(restore_view(&state, &row).await))
}

pub async fn restore_log(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(q): Query<LogQuery>,
) -> ApiResult<Json<Value>> {
    let row = state
        .store
        .restore_by_id(id)?
        .ok_or_else(|| ApiError("恢复记录不存在".into()))?;
    let Some(path) = row.log_path else {
        return Ok(Json(json!({ "text": "", "offset": 0, "eof": true })));
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => {
            return Ok(Json(json!({ "text": "", "offset": 0, "eof": true })));
        }
    };
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let offset = q.offset.min(len);
    use tokio::io::AsyncSeekExt;
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| ApiError(e.to_string()))?;
    let mut buf = Vec::new();
    (&mut file)
        .take(128 * 1024)
        .read_to_end(&mut buf)
        .await
        .map_err(|e| ApiError(e.to_string()))?;
    let text = String::from_utf8_lossy(&buf).to_string();
    let new_offset = offset + buf.len() as u64;
    Ok(Json(json!({
        "text": text,
        "offset": new_offset,
        "eof": new_offset >= len,
    })))
}

pub async fn stop_restore(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    state.runner.stop_restore(id).await.map_err(ApiError)?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn test_state() -> (tempfile::TempDir, AppState, i64) {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(
            crate::store::Store::open(&dir.path().join("t.db")).unwrap(),
        );
        let sealer = std::sync::Arc::new(crate::secrets::Sealer::from_key([1u8; 32]));
        let config = crate::config::Config {
            data_dir: dir.path().to_path_buf(),
            inbound_dir: "/upload".to_string(),
            smb_share: None,
            bind: "127.0.0.1:0".to_string(),
            admin_password: None,
            log_level: "warn".to_string(),
        };
        let runner = crate::runner::Runner::start(store.clone(), sealer.clone(), config.clone());
        let state = AppState {
            store: store.clone(),
            sealer: sealer.clone(),
            runner,
            config,
            transfers: Default::default(),
            windows_pairings: Default::default(),
            cloud_downloads: Default::default(),
            cloud_uploads: Default::default(),
            device_progress: Default::default(),
            setup_code: None,
        };
        let dest_id = store
            .insert_destination(
                "d",
                "clouddrive2",
                r#"{"address":"http://127.0.0.1:19798","root":"/115open/backup"}"#,
                None,
            )
            .unwrap();
        (dir, state, dest_id)
    }

    #[tokio::test]
    async fn 保留目录与边界校验拒绝非法远端目录() {
        let (_dir, state, dest_id) = test_state();
        // 合法：根路径本身与普通子目录
        assert!(validate_remote_dir(&state, dest_id, "/115open/backup").is_ok());
        assert!(validate_remote_dir(&state, dest_id, "/115open/backup/media").is_ok());
        // 保留目录（含其子目录）拒绝
        for bad in [
            "/115open/backup/quantumark",
            "/115open/backup/quantumark/config",
            "/115open/backup/quantumark/config/x",
        ] {
            let err = validate_remote_dir(&state, dest_id, bad).unwrap_err();
            assert!(err.0.contains("保留"), "{bad}: {}", err.0);
        }
        // 更深层同名目录不算保留
        assert!(validate_remote_dir(&state, dest_id, "/115open/backup/media/quantumark").is_ok());
        // 边界：前缀相似不算在根路径下
        assert!(validate_remote_dir(&state, dest_id, "/115open/backup2").is_err());
    }

    fn source(path: &str) -> InboundSource {
        InboundSource {
            path: path.to_string(),
            defaults: InboundOptions {
                isolate_after: 4,
                budget_bytes: 4096,
                ..Default::default()
            },
        }
    }

    #[test]
    fn 入站队列参数自洽() {
        let opts = build_inbound_options(&source("/upload"), None, "jin-nas", None, None).unwrap();
        // 这三个由模式写死：队列必须能排空，界面上不给选
        assert!(opts.delete_local);
        assert!(!opts.sync_delete);
        assert!(opts.local_trash.is_none());
        assert!(!opts.skip_adopt);
        assert!(opts.include.is_empty());
        // 没指定参数就用全局默认
        let ib = opts.inbound.expect("必须是入站任务");
        assert_eq!(ib.isolate_after, 4);
        assert_eq!(ib.budget_bytes, 4096);
        // 没指定排除规则就用默认表
        assert_eq!(opts.exclude, crate::model::default_excludes());
    }

    #[test]
    fn 入站队列按名称派生子目录() {
        let opts = build_inbound_options(&source("/upload/"), None, "jin nas", None, None).unwrap();
        // 投递目录第一层是设备名，队列必须有自己的子目录，否则两个队列会互相吞文件
        assert_eq!(opts.source, "/upload/jin_nas");

        let opts =
            build_inbound_options(&source("/upload"), Some("/photos/"), "jin-nas", None, None)
                .unwrap();
        assert_eq!(opts.source, "/upload/photos");
    }

    #[test]
    fn 入站队列子目录不许越界() {
        for bad in ["../x", "a/../b", "a//b", "a\\b"] {
            let err =
                build_inbound_options(&source("/upload"), Some(bad), "q", None, None).unwrap_err();
            assert!(!err.0.is_empty(), "{bad} 应该被拒绝");
        }
        // 前导斜杠只是书写习惯，规范化掉即可（不是越界）
        let opts =
            build_inbound_options(&source("/upload"), Some("/abs"), "q", None, None).unwrap();
        assert_eq!(opts.source, "/upload/abs");
    }

    #[test]
    fn 入站队列参数越界报错() {
        let bad = InboundOptions {
            isolate_after: 0,
            ..Default::default()
        };
        assert!(build_inbound_options(&source("/upload"), None, "q", None, Some(bad)).is_err());
        let bad = InboundOptions {
            pressure_batch: 999,
            ..Default::default()
        };
        assert!(build_inbound_options(&source("/upload"), None, "q", None, Some(bad)).is_err());
        // 队列自己指定的参数优先于全局默认
        let ok = InboundOptions {
            isolate_after: 9,
            ..Default::default()
        };
        let opts = build_inbound_options(&source("/upload"), None, "q", None, Some(ok)).unwrap();
        assert_eq!(opts.inbound.unwrap().isolate_after, 9);
    }

    #[test]
    fn 入站源路径必须是绝对路径() {
        for bad in ["upload", "", "/"] {
            assert!(build_inbound_options(&source(bad), None, "q", None, None).is_err());
        }
    }
}
