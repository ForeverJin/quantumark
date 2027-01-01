// 面向局域网应用的独立 Bearer 接口，不接受管理会话。
mod discovery;
pub mod mcp;
use super::*;
use crate::model::JobRow;
use crate::store::access::{AccessKey, Grant, Permission, local_path, scoped_source};
use axum::{
    Extension, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Request},
    middleware::{self, Next},
    routing::{get, post, put},
};
use std::net::{IpAddr, SocketAddr};

pub fn routes(state: Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .merge(devices::agent::routes())
        .route("/capabilities", get(discovery::capabilities))
        .route("/openapi.json", get(discovery::spec))
        .route("/docs", get(discovery::docs))
        .route("/status", get(status))
        .route("/tasks", get(tasks).post(create))
        .route("/tasks/{id}", get(detail).put(upsert))
        .route("/tasks/{id}/run", post(run))
        .route("/tasks/{id}/enable", post(enable))
        .route("/tasks/{id}/disable", post(disable))
        .route("/runs/{id}", get(run_state))
        .route("/capacity", get(capacity))
        .route("/devices", post(register_device))
        .route("/devices/{id}/plan", post(plan))
        .route("/devices/{id}/receipt", put(receipt))
        .layer(DefaultBodyLimit::max(32 * 1024))
        .layer(middleware::from_fn_with_state(state, authorize))
}

pub(super) fn private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => v.is_loopback() || v.is_private() || v.is_link_local(),
        IpAddr::V6(v) => v.is_loopback() || v.is_unique_local() || v.is_unicast_link_local(),
    }
}

pub(super) fn valid_secret(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

fn authenticate(state: &AppState, headers: &HeaderMap) -> Option<AccessKey> {
    let token = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer qm_")?;
    let (id, secret) = token.split_once('_')?;
    if !valid_secret(secret) {
        return None;
    }
    let key = state.store.access_key(id.parse().ok()?)?;
    let expected = state.sealer.open(&key.secret).ok()?;
    if expected.len() != secret.len()
        || expected
            .bytes()
            .zip(secret.bytes())
            .fold(0u8, |d, (a, b)| d | (a ^ b))
            != 0
    {
        return None;
    }
    Some(key)
}

async fn authorize(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut req: Request,
    next: Next,
) -> Response {
    if !private(peer.ip()) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error":"仅允许本机和局域网访问"})),
        )
            .into_response();
    }
    let Some(key) = authenticate(&state, req.headers()) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"密钥无效或已撤销"})),
        )
            .into_response();
    };
    if matches!(&key.grant, Grant::Managed {device_ids, ..} if device_ids.is_empty())
        && req.uri().path() != "/mcp"
    {
        return denied().into_response();
    }
    state.store.touch_access_key(key.id);
    req.extensions_mut().insert(key);
    next.run(req).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewKey {
    name: String,
    grant: Grant,
    #[serde(default)]
    can_run: bool,
    secret: String,
}

pub(super) fn label(name: &str) -> ApiResult<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err("名称为空、含控制字符或超过 128 字节".into());
    }
    Ok(name.to_string())
}

pub(super) fn segment(name: &str) -> ApiResult<()> {
    crate::jobs::inbound::validate_device_name(name)?;
    if name.starts_with('.') || name.ends_with('.') || name.eq_ignore_ascii_case("quantumark") {
        return Err("名称不能以点开头或结尾，也不能使用保留名".into());
    }
    Ok(())
}

pub async fn create_key(
    State(state): State<Arc<AppState>>,
    Json(mut input): Json<NewKey>,
) -> ApiResult<Json<Value>> {
    let name = label(&input.name)?;
    if !valid_secret(&input.secret) {
        return Err("密钥格式无效".into());
    }
    if let Grant::Local { root, .. } = &mut input.grant {
        *root = local_path(root.trim(), &state.config.data_dir)?;
    }
    match &input.grant {
        Grant::Managed {
            device_ids,
            permissions,
            cloud,
        } => {
            if let Some(scope) = cloud {
                mcp::validate_cloud(&state, scope)?;
            }
            if device_ids.is_empty() && (!permissions.is_empty() || input.can_run) {
                return Err("设备权限和运行权限需要选择受管设备".into());
            }
            if device_ids.len() > 64 || (device_ids.is_empty() && cloud.is_none()) {
                return Err("请选择 1 到 64 台受管设备".into());
            }
            for id in device_ids {
                let d = state.store.managed(Some(*id))?.pop().ok_or("设备不存在")?;
                inbound_job(&state, d.job)?;
            }
        }
        Grant::Local {
            device,
            destination_id,
            ..
        }
        | Grant::Device {
            device,
            destination_id,
        } => {
            segment(device)?;
            state
                .store
                .get_destination(*destination_id)?
                .ok_or("目的地不存在")?;
        }
        Grant::Task { job_id } => {
            let job = state.store.get_job(*job_id)?.ok_or("任务不存在")?;
            if inbound_options(&job).is_ok() {
                return Err("多设备计划请使用设备注册授权".into());
            }
        }
    }
    let secret = state.sealer.seal(&input.secret)?;
    let id = state.store.add_access_key(
        &name,
        &input.grant,
        input.can_run,
        &secret,
        &input.secret[60..],
    )?;
    Ok(Json(json!({"id":id})))
}

pub async fn keys(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({"items":state.store.access_keys()?})))
}

pub async fn revoke(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    state.store.revoke_access_key(id)?;
    Ok(Json(json!({"ok":true})))
}

pub(super) struct Error(StatusCode, String);
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
impl From<ApiError> for Error {
    fn from(e: ApiError) -> Self {
        Self(StatusCode::BAD_REQUEST, e.0)
    }
}
impl From<String> for Error {
    fn from(e: String) -> Self {
        Self(StatusCode::BAD_REQUEST, e)
    }
}
pub(super) fn denied() -> Error {
    Error(StatusCode::FORBIDDEN, "此密钥没有相应权限".into())
}
pub(super) fn missing() -> Error {
    Error(StatusCode::NOT_FOUND, "记录不存在或未授权".into())
}
pub(super) fn conflict(msg: &str) -> Error {
    Error(StatusCode::CONFLICT, msg.into())
}
pub(super) type Reply = Result<Json<Value>, Error>;

async fn status(Extension(key): Extension<AccessKey>) -> Json<Value> {
    Json(
        json!({"ok":true,"version":env!("CARGO_PKG_VERSION"),"can_run":key.can_run,"capabilities":"/api/v1/capabilities","openapi":"/api/v1/openapi.json","docs":"/api/v1/docs"}),
    )
}

fn visible(
    state: &AppState,
    key: &AccessKey,
) -> Result<std::collections::BTreeMap<i64, String>, Error> {
    if let Grant::Task { job_id } = key.grant {
        return Ok([(job_id, String::new())].into());
    }
    if let Grant::Managed { device_ids, .. } = &key.grant {
        // 共享计划的运行与统计必须另行授权，不依据目录推送权限放行。
        if !key.permits(Permission::Upload) {
            return Ok(Default::default());
        }
        return Ok(state
            .store
            .managed(None)?
            .into_iter()
            .filter(|d| device_ids.contains(&d.id))
            .map(|d| (d.job, String::new()))
            .collect());
    }
    Ok(state.store.api_bindings(key.id)?)
}

fn allowed(state: &AppState, key: &AccessKey, id: i64) -> Result<JobRow, Error> {
    if !visible(state, key)?.contains_key(&id) {
        return Err(missing());
    }
    let job = state.store.get_job(id)?.ok_or_else(missing)?;
    if matches!(key.grant, Grant::Managed { .. }) && inbound_options(&job).is_err() {
        return Err(denied());
    }
    Ok(job)
}

fn run_view_safe(r: &RunRow) -> Value {
    let stats = r
        .stats_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_default();
    json!({"id":r.id,"task_id":r.job_id,"status":r.status,"started_at":r.started_at,
        "finished_at":r.finished_at,"uploaded":stats["uploaded"],"uploaded_bytes":stats["uploaded_bytes"],"failed":stats["failed"]})
}

async fn describe(state: &AppState, j: &JobRow, external: &str) -> Result<Value, Error> {
    let last = state
        .store
        .list_runs(Some(j.id), 1)?
        .first()
        .map(run_view_safe);
    let inbound = inbound_options(j).is_ok();
    Ok(
        json!({"id":j.id,"name":j.name,"type":if inbound{"inbound"}else{&j.kind},
        "external_id":if external.is_empty(){None}else{Some(external)},"enabled":j.enabled,
        "schedule":j.cron,"keep":j.keep,"remote_dir":j.remote_dir,"active":state.runner.is_active(j.id).await,"last_run":last}),
    )
}

async fn tasks(State(state): State<Arc<AppState>>, Extension(key): Extension<AccessKey>) -> Reply {
    let mut items = Vec::new();
    for (id, ext) in visible(&state, &key)? {
        if let Some(j) = state.store.get_job(id)? {
            items.push(describe(&state, &j, &ext).await?)
        }
    }
    Ok(Json(json!({"items":items})))
}

async fn detail(
    State(state): State<Arc<AppState>>,
    Extension(key): Extension<AccessKey>,
    Path(id): Path<i64>,
) -> Reply {
    let j = allowed(&state, &key, id)?;
    let ext = visible(&state, &key)?.remove(&id).ok_or_else(missing)?;
    Ok(Json(describe(&state, &j, &ext).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    name: String,
    #[serde(rename = "type")]
    kind: Option<String>,
    device: Option<String>,
    external_id: Option<String>,
    source: Option<String>,
    schedule: Option<String>,
    keep: Option<i64>,
}

async fn create(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Json(body): Json<Registration>,
) -> Reply {
    save(s, k, body, None).await
}
async fn upsert(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(ext): Path<String>,
    Json(body): Json<Registration>,
) -> Reply {
    save(s, k, body, Some(ext)).await
}
async fn register_device(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Json(mut body): Json<Registration>,
) -> Reply {
    if !matches!(k.grant, Grant::Device { .. }) {
        return Err(denied());
    }
    if body.kind.as_deref().is_some_and(|t| t != "inbound") {
        return Err(ApiError("设备注册仅接受 inbound 类型".into()).into());
    }
    body.kind = Some("inbound".into());
    save(s, k, body, None).await
}

async fn save(
    state: Arc<AppState>,
    key: AccessKey,
    body: Registration,
    path_id: Option<String>,
) -> Reply {
    let name = label(&body.name)?;
    if !key.can_run
        && body
            .schedule
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    {
        return Err(denied());
    }
    let (device, destination) = match &key.grant {
        Grant::Task { .. } | Grant::Managed { .. } => return Err(denied()),
        Grant::Local {
            device,
            destination_id,
            ..
        }
        | Grant::Device {
            device,
            destination_id,
        } => (device, *destination_id),
    };
    if body.device.as_ref().is_some_and(|d| d != device) {
        return Err(denied());
    }
    if let (Some(a), Some(b)) = (&body.external_id, &path_id)
        && a != b
    {
        return Err(ApiError("外部标识不一致".into()).into());
    }
    let put = path_id.is_some();
    let ext = path_id.or(body.external_id).unwrap_or_else(|| {
        if matches!(key.grant, Grant::Device { .. }) {
            device.clone()
        } else {
            random_token(8)
        }
    });
    segment(&ext)?;
    let bindings = state.store.api_bindings(key.id)?;
    let existing = bindings
        .iter()
        .find(|(_, e)| e.eq_ignore_ascii_case(&ext))
        .map(|(id, _)| *id);
    if let Some(id) = existing {
        if !put {
            return Err(conflict("已注册，请使用 PUT 更新"));
        }
        if state.runner.is_active(id).await {
            return Err(conflict("任务正在排队或运行"));
        }
    }
    let dest = state
        .store
        .get_destination(destination)?
        .ok_or_else(missing)?
        .config()?;
    let root = dest.root.trim_end_matches('/');
    let base = if root.ends_with("/backup") {
        root.to_owned()
    } else {
        format!("{root}/backup")
    };
    let job = match &key.grant {
        Grant::Local { root, .. } => {
            let kind = body.kind.as_deref().unwrap_or("mirror");
            if !matches!(kind, "archive" | "mirror") || kind == "mirror" && body.keep.is_some() {
                return Err(ApiError("仅支持目录镜像或归档，只有归档能设置保留份数".into()).into());
            }
            let source = body
                .source
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| ApiError("缺少源目录".into()))?;
            let source = scoped_source(root, &source, &state.config.data_dir)?;
            // 分应用隔离云端目录，不能由调用方指定任意远端路径。
            let remote_dir = format!(
                "{base}/{device}/apps/{}/{}",
                key.id,
                ext.to_ascii_lowercase()
            );
            prepare_job(
                &state,
                &JobInput {
                    name,
                    kind: kind.into(),
                    enabled: true,
                    destination_id: destination,
                    remote_dir,
                    cron: body.schedule,
                    keep: body.keep,
                    options: json!({"source":source}),
                    mysql_password: None,
                    clear_mysql_password: false,
                },
            )?
        }
        Grant::Device { .. } => {
            if body.kind.as_deref() != Some("inbound")
                || body.source.is_some()
                || body.keep.is_some()
                || ext != *device
            {
                return Err(denied());
            }
            let subdir = if let Some(id) = existing {
                let (old, opts) = inbound_job(&state, id)?;
                if old.destination_id != destination {
                    return Err(denied());
                }
                crate::jobs::inbound::queue_subdir_of(
                    &opts.source,
                    &state.store.inbound_source().ok_or_else(missing)?.path,
                )
            } else {
                format!("api-{}-{}", key.id, random_token(8))
            };
            let (job, opts) = prepare_inbound_job(
                &state,
                &InboundJobInput {
                    name,
                    enabled: true,
                    destination_id: destination,
                    remote_dir: base,
                    cron: body.schedule,
                    subdir: Some(subdir),
                    exclude: None,
                    inbound: None,
                },
            )?;
            check_inbound_overlap(&state, &opts.source, existing)?;
            job
        }
        _ => return Err(denied()),
    };
    let row = JobRow {
        id: 0,
        name: job.name,
        enabled: true,
        kind: job.kind.as_str().into(),
        destination_id: destination,
        remote_dir: job.remote_dir,
        cron: job.cron,
        keep: job.keep,
        options_json: job.options_json,
        secret_sealed: None,
        created_at: 0,
        updated_at: 0,
    };
    let id = state
        .store
        .save_api_task(&key, &ext, &row, existing)
        .map_err(|e| conflict(&e))?;
    let mut view = describe(&state, &state.store.get_job(id)?.ok_or_else(missing)?, &ext).await?;
    if let Grant::Device { device, .. } = &key.grant {
        let (_, opts) = inbound_job(&state, id)?;
        let global = state.store.inbound_source().ok_or_else(missing)?;
        view["device"] = json!(device);
        view["queue"] = json!(crate::jobs::inbound::queue_subdir_of(
            &opts.source,
            &global.path
        ));
        view["smb_share"] = json!(state.config.smb_share);
        view["plan_url"] = json!(format!("/api/v1/devices/{id}/plan"));
        view["receipt_url"] = json!(format!("/api/inbound/{id}/receipts"));
    }
    Ok(Json(view))
}

async fn toggle(s: Arc<AppState>, k: AccessKey, id: i64, on: bool) -> Reply {
    if matches!(k.grant, Grant::Task { .. } | Grant::Managed { .. }) || !k.can_run {
        return Err(denied());
    }
    allowed(&s, &k, id)?;
    s.store.set_job_enabled(id, on)?;
    Ok(Json(json!({"id":id,"enabled":on})))
}
async fn enable(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(id): Path<i64>,
) -> Reply {
    toggle(s, k, id, true).await
}
async fn disable(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(id): Path<i64>,
) -> Reply {
    toggle(s, k, id, false).await
}

async fn run(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(id): Path<i64>,
) -> Reply {
    if !discovery::can_upload(&k) {
        return Err(denied());
    }
    let job = allowed(&s, &k, id)?;
    if matches!(k.grant, Grant::Task { .. }) && job.kind == "mirror" {
        let opts: MirrorOptions = serde_json::from_str(&job.options_json).map_err(|_| denied())?;
        if opts.delete_local || opts.sync_delete || opts.inbound.is_some() {
            return Err(denied());
        }
    }
    if !job.enabled {
        return Err(conflict("任务已停用"));
    }
    if get_cooldown(&s.store).is_some_and(|until| until > now()) {
        return Err(Error(
            StatusCode::TOO_MANY_REQUESTS,
            "当前处于风控冷却期".into(),
        ));
    }
    let handle = format!("api-{id}-{}", random_token(12));
    s.runner
        .enqueue(id, &handle)
        .await
        .map_err(|e| conflict(&e))?;
    Ok(Json(
        json!({"task_id":id,"run_id":handle,"status":"queued"}),
    ))
}

async fn run_state(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(handle): Path<String>,
) -> Reply {
    let id = if let Some(rest) = handle.strip_prefix("api-") {
        let (job, nonce) = rest.split_once('-').ok_or_else(missing)?;
        if nonce.len() != 24 || !nonce.bytes().all(|v| v.is_ascii_hexdigit()) {
            return Err(missing());
        }
        let job = job.parse::<i64>().map_err(|_| missing())?;
        allowed(&s, &k, job)?;
        let active = s.runner.has_trigger(job, &handle).await;
        match s.store.api_run_id(job, &handle)? {
            Some(id) => id,
            None if active => return Ok(Json(json!({"task_id":job,"status":"queued"}))),
            None => return Err(missing()),
        }
    } else {
        handle.parse().map_err(|_| missing())?
    };
    let r = s.store.run_by_id(id)?.ok_or_else(missing)?;
    allowed(&s, &k, r.job_id)?;
    Ok(Json(run_view_safe(&r)))
}

async fn capacity(State(s): State<Arc<AppState>>, Extension(k): Extension<AccessKey>) -> Reply {
    if matches!(k.grant, Grant::Managed { .. }) {
        return devices::agent::list(State(s), Extension(k)).await;
    }
    let mut items = Vec::new();
    let mut managed = devices::ManagedByJob::default();
    for id in visible(&s, &k)?.into_keys() {
        let Some(job) = s.store.get_job(id)? else {
            continue;
        };
        let mut item = json!({"id":id,"name":job.name});
        if let Grant::Device { device, .. } = &k.grant {
            item["device"] = device_usage(&s, id, &mut managed, &mut Default::default())?
                .into_iter()
                .find(|d| d["name"] == *device)
                .unwrap_or(Value::Null);
        } else if capacity_mode(&job) == "mirror" {
            let (files, bytes) = s.store.mirror_usage(id)?;
            item["files"] = json!(files);
            item["cloud_bytes"] = json!(bytes);
            item["source_bytes"] = json!(
                s.store
                    .last_success_stats(id)?
                    .and_then(|(_, st)| st.local_bytes)
            );
        } else {
            let usage = s.store.archive_usage(id)?;
            item["history_bytes"] = json!(usage.bytes);
            if let Some((_, stats)) = usage.latest {
                item["cloud_bytes"] = json!(stats.uploaded_bytes);
                item["source_bytes"] = json!(if stats.mysql_sizes.is_empty() {
                    stats.local_bytes
                } else {
                    Some(stats.mysql_sizes.values().sum::<u64>())
                });
            }
        }
        items.push(item);
    }
    Ok(Json(json!({"items":items})))
}

fn check_device(s: &AppState, k: &AccessKey, id: i64, device: &str) -> Result<(), Error> {
    if !matches!(&k.grant,Grant::Device{device:d,..} if d==device) {
        return Err(denied());
    }
    allowed(s, k, id)?;
    Ok(())
}
async fn plan(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(id): Path<i64>,
    Json(body): Json<InboundPlanInput>,
) -> Reply {
    check_device(&s, &k, id, &body.device)?;
    let Json(mut result) = inbound_plan(State(s), Path(id), Json(body)).await?;
    result.as_object_mut().unwrap().remove("queue_source");
    Ok(Json(result))
}
async fn receipt(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(id): Path<i64>,
    Json(body): Json<ReceiptAccess>,
) -> Reply {
    check_device(&s, &k, id, &body.device)?;
    Ok(set_device_receipt(State(s), Path(id), Json(body)).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mysql镜像无增量时概览与开放接口仍按索引统计() {
        let (_dir, state, dest_id) = crate::web::api::tests::test_state();
        let s = Arc::new(state);
        let job_id = s
            .store
            .insert_job(
                "数据库",
                true,
                "mysql",
                dest_id,
                "/backup/db",
                None,
                None,
                r#"{"mode":"mirror","source":"/host/mysql"}"#,
                None,
            )
            .unwrap();
        s.store
            .upsert_file(&crate::model::FileRow {
                job_id,
                rel: "ibdata1".into(),
                size: 256,
                mtime_ns: 0,
                sha1: None,
                remote_path: "/backup/db/ibdata1".into(),
                updated_at: 0,
            })
            .unwrap();
        for uploaded in [1, 0] {
            let run = s.store.start_run(job_id, "manual", "").unwrap();
            let stats = crate::model::RunStats {
                uploaded,
                uploaded_bytes: uploaded * 256,
                local_bytes: Some(256),
                ..Default::default()
            };
            s.store.finish_run(run, "success", &stats, None).unwrap();
        }
        let key = AccessKey {
            id: 1,
            name: "只读".into(),
            grant: Grant::Task { job_id },
            can_run: false,
            suffix: String::new(),
            last_used: None,
            created_at: 0,
            secret: String::new(),
        };
        let Json(view) = overview(State(s.clone()), Query(OverviewQuery { transfers: false }))
            .await
            .unwrap();
        let Json(api) = capacity(State(s), Extension(key)).await.ok().unwrap();
        for data in [&view["jobs"][0]["local_backup"], &api["items"][0]] {
            assert_eq!(data["cloud_bytes"], 256);
            assert_eq!(data["source_bytes"], 256);
            assert_eq!(data["files"], 1);
        }
    }

    #[test]
    fn 限制开放接口的连接来源() {
        for ip in [
            "127.0.0.1",
            "::1",
            "192.168.8.114",
            "::ffff:10.0.0.1",
            "fd01::1",
        ] {
            assert!(private(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["203.0.113.1", "::ffff:203.0.113.1", "2001:db8::1"] {
            assert!(!private(ip.parse().unwrap()), "{ip}");
        }
    }
}
