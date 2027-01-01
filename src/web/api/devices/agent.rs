// 受管设备的开放接口只返回显式列出的字段，不下发脚本、设备密钥或管理会话。
use super::*;
use crate::store::access::{AccessKey, Grant, Permission};
use axum::{
    Extension, Router,
    routing::{get, post, put},
};
use open::{Reply, denied, missing};

pub(in crate::web::api) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/managed-devices", get(list))
        .route("/managed-devices/{id}", get(detail))
        .route(
            "/managed-devices/{id}/folders",
            get(folders).post(create_folder),
        )
        .route(
            "/managed-devices/{id}/folders/{fid}",
            put(edit_folder).delete(remove),
        )
        .route("/managed-devices/{id}/folders/{fid}/status", get(status))
        .route("/managed-devices/{id}/folders/{fid}/history", get(history))
        .route(
            "/managed-devices/{id}/folders/{fid}/run",
            post(request_push),
        )
        .route("/managed-devices/{id}/folders/{fid}/enable", post(enable))
        .route("/managed-devices/{id}/folders/{fid}/disable", post(disable))
}

pub(super) fn load(
    s: &AppState,
    k: &AccessKey,
    id: i64,
) -> Result<(Managed, Profile), open::Error> {
    let Grant::Managed { device_ids, .. } = &k.grant else {
        return Err(denied());
    };
    if !device_ids.contains(&id) {
        return Err(missing());
    }
    let d = s.store.managed(Some(id))?.pop().ok_or_else(missing)?;
    inbound_job(s, d.job).map_err(|_| missing())?;
    let p = Profile::read(s, &d)?;
    Ok((d, p))
}

fn folder<'a>(p: &'a Profile, fid: &str) -> Result<&'a Folder, open::Error> {
    p.folders.iter().find(|f| f.id == fid).ok_or_else(missing)
}

fn folder_view(s: &AppState, d: &Managed, p: &Profile, f: &Folder) -> ApiResult<Value> {
    let prefix = if f.transfer {
        format!("转存-{}", f.id)
    } else {
        f.subdir.clone()
    };
    let schedule = if !f.schedule.is_empty() {
        f.schedule.clone()
    } else if !p.schedule.is_empty() {
        p.schedule.clone()
    } else {
        default_time(s)?
    };
    let state = if !p.enabled || !f.enabled {
        "paused"
    } else if d.secret.is_none() {
        "unpaired"
    } else if f.requested {
        "requested"
    } else {
        match f.ok {
            None => "waiting",
            Some(true) => "reported",
            Some(false) => "failed",
        }
    };
    Ok(
        json!({"id":f.id,"label":f.label,"source":p.source(&f.subdir),"transfer":f.transfer,
        "enabled":f.enabled,"exclude":f.exclude,"schedule":f.schedule,"effective_schedule":schedule,
        "push_state":state,"last_report":f.last,"local_bytes":f.bytes,"local_files":f.files,
        "cloud_bytes":s.store.folder_usage(d.job, &format!("{}/{}",d.name,prefix))?,
        "cloud_prefix":format!("{}/{}",d.name,prefix),
        "requires_transfer_authorization":f.transfer && f.ok.is_none()}),
    )
}

fn views(s: &AppState, d: &Managed, p: &Profile) -> ApiResult<Vec<Value>> {
    p.folders.iter().map(|f| folder_view(s, d, p, f)).collect()
}

fn device_view(s: &AppState, k: &AccessKey, d: &Managed, p: &Profile) -> ApiResult<Value> {
    let job = s.store.get_job(d.job)?.ok_or("计划不存在")?;
    let mut view = json!({"id":d.id,"name":d.name,"label":p.label,"platform":p.platform,
        "enabled":p.enabled,"paired":d.secret.is_some(),"last_seen":d.seen,
        "awaiting_first_poll":d.awaiting_first_poll,
        "online":d.seen.is_some_and(|t| now()-t < 900),"schedule":p.schedule,
        "default_schedule":default_time(s)?,"folders":views(s,d,p)?,
        "plan":{"id":job.id,"enabled":job.enabled,"schedule":job.cron}});
    if p.platform == "windows" && k.permits(Permission::Pair) {
        view["smb_share"] = json!(pairing::configured_share(s).ok().flatten());
    }
    Ok(view)
}

pub(in crate::web::api) async fn list(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
) -> Reply {
    let Grant::Managed { device_ids, .. } = &k.grant else {
        return Err(denied());
    };
    let mut items = Vec::new();
    for d in s.store.managed(None)? {
        if device_ids.contains(&d.id) {
            let p = Profile::read(&s, &d)?;
            items.push(device_view(&s, &k, &d, &p)?);
        }
    }
    Ok(Json(json!({"items":items})))
}

pub(in crate::web::api) async fn detail(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(id): Path<i64>,
) -> Reply {
    let (d, p) = load(&s, &k, id)?;
    Ok(Json(device_view(&s, &k, &d, &p)?))
}

pub(in crate::web::api) async fn folders(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(id): Path<i64>,
) -> Reply {
    let (d, p) = load(&s, &k, id)?;
    Ok(Json(json!({"items":views(&s,&d,&p)?})))
}

pub(in crate::web::api) async fn status(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path((id, fid)): Path<(i64, String)>,
) -> Reply {
    let (d, p) = load(&s, &k, id)?;
    Ok(Json(folder_view(&s, &d, &p, folder(&p, &fid)?)?))
}

pub(in crate::web::api) async fn history(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path((id, fid)): Path<(i64, String)>,
) -> Reply {
    if !k.permits(Permission::History) {
        return Err(denied());
    }
    let (_, p) = load(&s, &k, id)?;
    Ok(Json(json!({"items":folder(&p,&fid)?.history})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::web::api) struct Input {
    label: Option<String>,
    source: Option<String>,
    transfer: Option<bool>,
    schedule: Option<String>,
    exclude: Option<Vec<String>>,
}

fn write_allowed(k: &AccessKey, transfer: bool) -> bool {
    k.permits(if transfer {
        Permission::Transfer
    } else {
        Permission::Backup
    })
}

fn save(s: &AppState, k: &AccessKey, id: i64, fid: Option<String>, body: Input) -> Reply {
    let (d, p) = load(s, k, id)?;
    let old = fid.as_deref().map(|v| folder(&p, v)).transpose()?;
    let transfer = body
        .transfer
        .unwrap_or_else(|| old.is_some_and(|f| f.transfer));
    let timing = body
        .schedule
        .or_else(|| old.map(|f| f.schedule.clone()))
        .unwrap_or_else(|| "manual".into());
    let label = body
        .label
        .or_else(|| old.map(|f| f.label.clone()))
        .ok_or_else(|| ApiError("缺少目录名称".into()))?;
    let source = body
        .source
        .or_else(|| old.map(|f| p.source(&f.subdir)))
        .ok_or_else(|| ApiError("缺少电脑上的完整路径".into()))?;
    let exclude = body
        .exclude
        .or_else(|| old.map(|f| f.exclude.clone()))
        .unwrap_or_default();
    let modifies =
        old.is_none_or(|f| f.label != label || f.exclude != exclude || f.transfer != transfer);
    if modifies
        && (!write_allowed(k, transfer) || old.is_some_and(|f| !write_allowed(k, f.transfer)))
    {
        return Err(denied());
    }
    if old.map_or("manual", |f| &f.schedule) != timing && !k.permits(Permission::Schedule) {
        return Err(denied());
    }
    // 调整转存周期也可能启动清理，始终要求转存授权。只读密钥不得刷新配置版本。
    if (transfer && !k.permits(Permission::Transfer))
        || (!modifies && !k.permits(Permission::Schedule) && !write_allowed(k, transfer))
    {
        return Err(denied());
    }
    let install = transfer && !old.is_some_and(|f| f.transfer);
    let mut result = apply(
        s,
        d,
        p,
        Change::SaveFolder {
            id: fid.clone(),
            label,
            source,
            transfer,
            exclude,
            schedule: timing,
        },
    )?;
    if let Some(fid) = fid {
        result.0["id"] = json!(fid);
    }
    result.0["requires_install"] = json!(install);
    Ok(result)
}

pub(in crate::web::api) async fn create_folder(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(id): Path<i64>,
    Json(body): Json<Input>,
) -> Reply {
    save(&s, &k, id, None, body)
}

pub(in crate::web::api) async fn edit_folder(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path((id, fid)): Path<(i64, String)>,
    Json(body): Json<Input>,
) -> Reply {
    save(&s, &k, id, Some(fid), body)
}

async fn remove(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path((id, fid)): Path<(i64, String)>,
) -> Reply {
    let (d, p) = load(&s, &k, id)?;
    if !k.permits(Permission::Remove)
        || (folder(&p, &fid)?.transfer && !k.permits(Permission::Transfer))
    {
        return Err(denied());
    }
    Ok(apply(&s, d, p, Change::RemoveFolder { id: fid })?)
}

fn action(s: &AppState, k: &AccessKey, (id, fid): (i64, String), action: FolderAction) -> Reply {
    let (d, p) = load(s, k, id)?;
    let f = folder(&p, &fid)?;
    let run = matches!(action, FolderAction::Run);
    let allowed = if run {
        k.can_run
    } else {
        k.permits(Permission::Schedule)
    };
    if !allowed || (f.transfer && !k.permits(Permission::Transfer)) {
        return Err(denied());
    }
    if run && (!p.enabled || !f.enabled || d.secret.is_none()) {
        return Err(open::conflict("请先启用设备和目录，并在电脑上安装授权脚本"));
    }
    let mut result = apply(
        s,
        d,
        p,
        Change::Batch {
            ids: vec![fid],
            action,
        },
    )?;
    if run {
        result.0["push_state"] = json!("requested");
    }
    Ok(result)
}

pub(in crate::web::api) async fn request_push(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(ids): Path<(i64, String)>,
) -> Reply {
    action(&s, &k, ids, FolderAction::Run)
}
pub(in crate::web::api) async fn enable(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(ids): Path<(i64, String)>,
) -> Reply {
    action(&s, &k, ids, FolderAction::Enable)
}
pub(in crate::web::api) async fn disable(
    State(s): State<Arc<AppState>>,
    Extension(k): Extension<AccessKey>,
    Path(ids): Path<(i64, String)>,
) -> Reply {
    action(&s, &k, ids, FolderAction::Pause)
}
