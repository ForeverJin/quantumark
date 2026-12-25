// 独立的设备控制面。只保存加密的相对投递层级，电脑上的授权根和挂载点只写入下载脚本。
use super::*;
use crate::{jobs::inbound as plan, store::devices::Managed};
use axum::extract::ConnectInfo;
use serde::Serialize;
use std::collections::BTreeMap;
use std::net::SocketAddr;

#[derive(Deserialize, Serialize)]
struct Profile {
    platform: String,
    label: String,
    enabled: bool,
    schedule: String,
    folders: Vec<Folder>,
    revision: String,
}
#[derive(Deserialize, Serialize)]
struct Folder {
    id: String,
    label: String,
    subdir: String,
    #[serde(default)]
    exclude: Vec<String>,
    schedule: String,
    enabled: bool,
    requested: bool,
    created: i64,
    history: Vec<Value>,
    last: Option<i64>,
    ok: Option<bool>,
    bytes: Option<i64>,
    files: Option<i64>,
}
impl Profile {
    fn seal(&self, s: &AppState) -> ApiResult<String> {
        Ok(s.sealer
            .seal(&serde_json::to_string(self).map_err(|_| "配置编码失败")?)?)
    }
    fn read(s: &AppState, d: &Managed) -> ApiResult<Self> {
        serde_json::from_str(&s.sealer.open(&d.config)?).map_err(|_| "设备配置无法读取".into())
    }
    fn source(&self, subdir: &str) -> String {
        if self.platform == "windows" {
            format!("{}:{}", &subdir[..1], subdir[1..].replace('/', "\\"))
        } else {
            format!("/{subdir}")
        }
    }
}
fn get(s: &AppState, id: i64) -> ApiResult<(Managed, Profile)> {
    let d = s.store.managed(Some(id))?.pop().ok_or("设备不存在")?;
    let p = Profile::read(s, &d)?;
    Ok((d, p))
}
fn schedule(v: &str, inherit: bool) -> ApiResult<()> {
    if (inherit && v.is_empty())
        || v == "manual"
        || (v.split_whitespace().count() == 5 && crate::scheduler::parse(v).is_ok())
    {
        Ok(())
    } else {
        Err("请填写五段 cron 或选择手动".into())
    }
}
fn due(f: &Folder, default: &str) -> bool {
    let expr = if f.schedule.is_empty() {
        default
    } else {
        &f.schedule
    };
    if f.requested {
        return true;
    }
    if expr == "manual" {
        return false;
    }
    let ts = f.last.unwrap_or(f.created);
    use chrono::TimeZone;
    let Some(t) = chrono::Local.timestamp_opt(ts, 0).single() else {
        return false;
    };
    crate::scheduler::parse(expr)
        .ok()
        .and_then(|s| s.after(&t).next())
        .is_some_and(|next| next.timestamp() <= now())
}
// 一次请求只读取一遍受管设备。没有入站计划时不查表，也不跨请求保留设备配置。
#[derive(Default)]
pub(super) struct ManagedByJob(Option<BTreeMap<i64, Vec<Managed>>>);

impl ManagedByJob {
    pub(super) fn for_job(
        &mut self,
        store: &crate::store::Store,
        job: i64,
    ) -> ApiResult<&[Managed]> {
        if self.0.is_none() {
            let mut groups = BTreeMap::<i64, Vec<Managed>>::new();
            for d in store.managed(None)? {
                groups.entry(d.job).or_default().push(d);
            }
            self.0 = Some(groups);
        }
        Ok(self
            .0
            .as_ref()
            .and_then(|g| g.get(&job))
            .map_or(&[], Vec::as_slice))
    }
}

pub(super) fn add_sources(
    s: &AppState,
    devices: &[Managed],
    sources: &mut BTreeMap<String, Value>,
    details: &mut transfers::Details,
) -> ApiResult<()> {
    for d in devices {
        let p = Profile::read(s, d)?;
        let info = details.entry(d.name.clone()).or_default();
        info["online"] = json!(d.seen.is_some_and(|at| now() - at < 900));
        info["enabled"] = json!(p.enabled);
        info["paired"] = json!(d.secret.is_some());
        info["failed"] = json!(
            p.folders
                .iter()
                .filter(|f| f.enabled && f.ok == Some(false))
                .count()
        );
        // 一次批量回执可能只包含部分目录，不把累计扫描量当成本次发送量。
        if let Some(last) = p.folders.iter().filter_map(|f| f.last).max() {
            let batch: Vec<_> = p
                .folders
                .iter()
                .filter(|f| f.last == Some(last))
                .filter_map(|f| f.history.first())
                .collect();
            let sum = |key: &str| batch.iter().map(|r| r[key].as_u64()).sum::<Option<u64>>();
            info["reported_at"] = json!(fmt_ts(last));
            info["sent"] = json!(sum("sent"));
            info["sent_bytes"] = json!(sum("sent_bytes"));
        }
        if d.secret.is_none() {
            continue;
        }
        sources.remove(&d.name);
        if !p.folders.is_empty() && p.folders.iter().all(|f| f.bytes.is_some()) {
            let bytes: i64 = p.folders.iter().filter_map(|f| f.bytes).sum();
            let files: i64 = p.folders.iter().filter_map(|f| f.files).sum();
            let at = p
                .folders
                .iter()
                .filter_map(|f| {
                    f.history
                        .iter()
                        .find(|v| v["ok"] == true)
                        .and_then(|v| v["at"].as_str())
                })
                .max();
            sources.insert(
                d.name.clone(),
                json!({"bytes":bytes,"files":files,"at_text":at}),
            );
        }
    }
    Ok(())
}
fn default_time(s: &AppState) -> ApiResult<String> {
    Ok(s.store
        .get_setting("device_push_schedule")?
        .unwrap_or_else(|| "*/30 * * * *".to_string()))
}
pub async fn set_default(
    State(s): State<Arc<AppState>>,
    Json(v): Json<String>,
) -> ApiResult<Json<Value>> {
    schedule(&v, false)?;
    s.store.set_setting("device_push_schedule", &v)?;
    Ok(Json(json!({"ok":true})))
}
pub async fn list(State(s): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let mut items = vec![];
    for d in s.store.managed(None)? {
        let p = Profile::read(&s, &d)?;
        let mut v = json!(p);
        for (row, f) in v["folders"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(&p.folders)
        {
            row["source"] = json!(p.source(&f.subdir));
            row["last_text"] = json!(fmt_ts_opt(f.last));
            row["cloud"] = json!(
                s.store
                    .folder_usage(d.job, &format!("{}/{}", d.name, f.subdir))?
            );
        }
        v["id"] = json!(d.id);
        v["job"] = json!(d.job);
        v["name"] = json!(d.name);
        v["paired"] = json!(d.secret.is_some());
        v["seen"] = json!(fmt_ts_opt(d.seen));
        v["online"] = json!(d.seen.is_some_and(|t| now() - t < 900));
        items.push(v);
    }
    Ok(Json(
        json!({"items":items,"share":s.config.smb_share,"schedule":default_time(&s)?}),
    ))
}
#[derive(Deserialize)]
pub struct Create {
    job: i64,
    name: String,
    platform: String,
    schedule: String,
}
pub async fn create(
    State(s): State<Arc<AppState>>,
    Json(b): Json<Create>,
) -> ApiResult<Json<Value>> {
    let (job, _) = inbound_job(&s, b.job)?;
    open::segment(&b.name)?;
    let prefix =
        format!("{}/{}", job.remote_dir.trim_end_matches('/'), b.name).to_ascii_lowercase();
    if s.store.list_jobs()?.iter().any(|other| {
        let path = other.remote_dir.trim_end_matches('/').to_ascii_lowercase();
        other.destination_id == job.destination_id
            && other.id != job.id
            && (path == prefix || path.starts_with(&format!("{prefix}/")))
    }) {
        return Err("此设备的云端目录已由其他任务使用，请更换设备名".into());
    }
    if let Some(crate::store::access::Grant::Device { device, .. }) = s.store.api_grant(b.job)?
        && device != b.name
    {
        return Err("专属计划只能登记授权设备".into());
    }
    if !matches!(b.platform.as_str(), "windows" | "macos" | "linux") {
        return Err("请选择操作系统".into());
    }
    schedule(&b.schedule, true)?;
    let p = Profile {
        platform: b.platform,
        label: b.name.clone(),
        enabled: true,
        schedule: b.schedule,
        folders: vec![],
        revision: random_token(12),
    };
    let id = s.store.manage(b.job, &b.name, &p.seal(&s)?)?;
    Ok(Json(json!({"id":id})))
}
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Change {
    Batch {
        ids: Vec<String>,
        action: FolderAction,
    },
    Edit {
        label: String,
        schedule: String,
    },
    Toggle,
    Revoke,
    Remove,
    SaveFolder {
        id: Option<String>,
        label: String,
        source: String,
        #[serde(default)]
        exclude: Vec<String>,
        schedule: String,
    },
    ToggleFolder {
        id: String,
    },
    RemoveFolder {
        id: String,
    },
    Run {
        id: String,
    },
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderAction {
    Enable,
    Pause,
    Run,
    Schedule(String),
}

pub async fn change(
    State(s): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(op): Json<Change>,
) -> ApiResult<Json<Value>> {
    let (d, mut p) = get(&s, id)?;
    let mut secret = d.secret.as_deref();
    match op {
        Change::Batch { ids, action } => {
            // 同一台设备的目录共用一份配置，整批校验通过后只写一次。
            let selected: std::collections::HashSet<_> = ids.iter().collect();
            let folders: Vec<_> = p
                .folders
                .iter_mut()
                .filter(|f| selected.contains(&f.id))
                .collect();
            if ids.is_empty() || folders.len() != ids.len() {
                return Err("请选择此设备下有效且不重复的目录".into());
            }
            match action {
                FolderAction::Schedule(ref v) => schedule(v, true)?,
                FolderAction::Run
                    if !p.enabled || secret.is_none() || folders.iter().any(|f| !f.enabled) =>
                {
                    return Err("请先安装脚本并启用设备及所有选中目录".into());
                }
                _ => {}
            }
            for f in folders {
                match action {
                    FolderAction::Schedule(ref v) => f.schedule.clone_from(v),
                    FolderAction::Run => f.requested = true,
                    FolderAction::Enable => f.enabled = true,
                    FolderAction::Pause => {
                        f.enabled = false;
                        f.requested = false;
                    }
                }
            }
        }
        Change::Edit { label, schedule: v } => {
            schedule(&v, true)?;
            p.label = open::label(&label)?;
            p.schedule = v;
        }
        Change::Toggle => p.enabled = !p.enabled,
        Change::Revoke => secret = None,
        Change::Remove => {
            s.store.unmanage(id)?;
            return Ok(Json(json!({})));
        }
        Change::SaveFolder {
            id,
            label,
            source,
            exclude,
            schedule: v,
        } => {
            schedule(&v, true)?;
            if exclude.len() > 32
                || exclude.iter().any(|v| {
                    v.is_empty()
                        || v.len() > 128
                        || v.contains(['/', '\\', '*', '?'])
                        || v.chars().any(char::is_control)
                })
            {
                return Err(
                    "排除项应为文件名或目录名，每项最多 128 字节，最多 32 项，不支持通配符".into(),
                );
            }
            let src = if p.platform == "windows" {
                plan::windows_source(&source)?
            } else {
                plan::normalize_source_input(&source)?
            };
            let subdir = plan::derive_subdir(&src)?;
            let mut all: Vec<_> = p
                .folders
                .iter()
                .filter(|f| Some(&f.id) != id.as_ref())
                .enumerate()
                .map(|(n, f)| (n + 1, format!("/{}", f.subdir)))
                .collect();
            all.push((all.len() + 1, src));
            plan::check_sources(&all)?;
            let label = open::label(&label)?;
            if let Some(id) = id {
                let f = p
                    .folders
                    .iter_mut()
                    .find(|f| f.id == id)
                    .ok_or("目录不存在")?;
                if f.subdir != subdir {
                    return Err("更换路径请新增目录，再移除原条目".into());
                }
                f.exclude = exclude;
                f.label = label;
                f.schedule = v;
            } else {
                p.folders.push(Folder {
                    id: random_token(10),
                    label,
                    subdir,
                    exclude,
                    schedule: v,
                    enabled: true,
                    requested: false,
                    created: now(),
                    history: vec![],
                    last: None,
                    ok: None,
                    bytes: None,
                    files: None,
                });
            }
        }
        Change::ToggleFolder { id } => {
            let f = p
                .folders
                .iter_mut()
                .find(|f| f.id == id)
                .ok_or("目录不存在")?;
            f.enabled = !f.enabled;
            f.requested = false;
        }
        Change::RemoveFolder { id } => p.folders.retain(|f| f.id != id),
        Change::Run { id } => {
            let f = p
                .folders
                .iter_mut()
                .find(|f| f.id == id)
                .ok_or("目录不存在")?;
            if !p.enabled || !f.enabled || secret.is_none() {
                return Err("请先启用设备、目录并安装脚本".into());
            }
            f.requested = true;
        }
    }
    p.revision = random_token(12);
    s.store.update_managed(&d, &p.seal(&s)?, secret)?;
    Ok(Json(json!({"ok":true})))
}
#[derive(Deserialize)]
pub struct Install {
    secret: String,
    mount: String,
    roots: Vec<String>,
}
pub async fn install(
    State(s): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(b): Json<Install>,
) -> ApiResult<Json<Value>> {
    let (d, mut p) = get(&s, id)?;
    if !open::valid_secret(&b.secret) {
        return Err("设备密钥无效".into());
    }
    let (_, opts) = inbound_job(&s, d.job)?;
    let queue = plan::queue_subdir_of(
        &opts.source,
        &s.store.inbound_source().ok_or("请先配置中转目录")?.path,
    );
    if !mirror::is_safe_rel(&queue) || queue.contains(':') || queue.chars().any(char::is_control) {
        return Err("中转子目录不合法".into());
    }
    let win = p.platform == "windows";
    // Mac 可以提供 SMB 地址，由本机系统连接。账号和密码由 macOS 管理。
    let mut smb = None;
    let mount = if win {
        plan::windows_share(&b.mount)?
    } else if p.platform == "macos" && b.mount.starts_with("smb://") {
        let (host, path) = b.mount[6..]
            .split_once('/')
            .ok_or("请填写 smb://主机/共享名")?;
        if host.is_empty()
            || !host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
            || host.trim_matches('.').is_empty()
            || path.starts_with('/')
        {
            return Err(
                "SMB 地址请使用主机名或 IPv4 和原始共享名，不要填写账号、密码，共享名按 Finder 原文填写".into(),
            );
        }
        let path = plan::normalize_mount_input(&format!("/{path}"))?;
        smb = Some(json!({"host":host,"share":path.split('/').nth(1)}));
        format!("/Volumes{path}")
    } else {
        plan::normalize_mount_input(&b.mount)?
    };
    if p.platform == "macos" && !mount.starts_with("/Volumes/") {
        return Err("请填写 smb://主机/共享名 或 /Volumes/已挂载共享名".into());
    }
    let mut roots = vec![];
    for raw in b.roots {
        let root = if win {
            plan::windows_source(&raw)?
        } else {
            plan::normalize_source_input(&raw)?
        };
        roots.push(plan::derive_subdir(&root)?);
    }
    if roots.is_empty() || roots.len() > 64 {
        return Err("请指定 1 到 64 个电脑端授权目录".into());
    }
    for f in &p.folders {
        if !roots
            .iter()
            .any(|r| f.subdir == *r || f.subdir.starts_with(&format!("{r}/")))
        {
            return Err("授权范围没有覆盖已有目录".into());
        }
    }
    let cfg = json!({"id":id,"platform":p.platform,"smb":smb,"device":d.name,"queue":queue,"mount":mount,"roots":roots,"minutes":5,"key":format!("managed-{id}"),"sources":[]});
    // 浏览器在下载时填入独立的设备凭据，响应不含凭据。
    let script = plan::device_script(win, &cfg);
    p.revision = random_token(12);
    s.store
        .update_managed(&d, &p.seal(&s)?, Some(&s.sealer.seal(&b.secret)?))?;
    Ok(Json(json!({"script":script})))
}
#[derive(Deserialize)]
pub struct Poll {
    #[serde(default)]
    manual: bool,
    revision: Option<String>,
    results: Option<Vec<Report>>,
}
#[derive(Deserialize)]
struct Report {
    id: String,
    ok: bool,
    bytes: i64,
    files: i64,
    sent: Option<i64>,
    sent_bytes: Option<i64>,
}
pub async fn sync(
    State(s): State<Arc<AppState>>,
    Path(id): Path<i64>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Poll>,
) -> Result<Json<Value>, StatusCode> {
    let unauthorized = StatusCode::UNAUTHORIZED;
    if !open::private(addr.ip()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let key = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| open::valid_secret(v))
        .ok_or(unauthorized)?;
    let (d, mut p) = get(&s, id).map_err(|_| unauthorized)?;
    let expected = s
        .sealer
        .open(d.secret.as_deref().ok_or(unauthorized)?)
        .map_err(|_| unauthorized)?;
    if expected.len() != key.len()
        || expected
            .bytes()
            .zip(key.bytes())
            .fold(0u8, |a, (x, y)| a | (x ^ y))
            != 0
    {
        return Err(unauthorized);
    }
    // 快捷指令允许在周期之外手动推送，仍限制在当前设备已启用的目录内。
    if body.manual && p.platform != "macos" {
        return Err(StatusCode::FORBIDDEN);
    }
    let conflict = StatusCode::CONFLICT;
    s.store.heartbeat(&d).map_err(|_| conflict)?;
    let timing = if p.schedule.is_empty() {
        default_time(&s).map_err(|_| conflict)?
    } else {
        p.schedule.clone()
    };
    if let Some(results) = body.results {
        if body.revision.as_ref() != Some(&p.revision) || !p.enabled {
            return Err(conflict);
        }
        let mut seen = std::collections::HashSet::new();
        let reported_at = now();
        for r in results {
            if !seen.insert(r.id.clone()) {
                return Err(conflict);
            }
            let f = p
                .folders
                .iter_mut()
                .find(|f| f.id == r.id && f.enabled && (body.manual || due(f, &timing)))
                .ok_or(conflict)?;
            if !(0..=1 << 55).contains(&r.bytes) || !(0..=1 << 45).contains(&r.files) {
                return Err(StatusCode::BAD_REQUEST);
            }
            if r.sent.is_some_and(|v| !(0..=r.files).contains(&v))
                || r.sent_bytes.is_some_and(|v| !(0..=r.bytes).contains(&v))
                || r.sent.is_some() != r.sent_bytes.is_some()
            {
                return Err(StatusCode::BAD_REQUEST);
            }
            f.last = Some(reported_at);
            f.ok = Some(r.ok);
            f.history.insert(
                0,
                json!({"at":fmt_ts(reported_at),"ok":r.ok,"bytes":r.bytes,"files":r.files,
                       "sent":r.sent,"sent_bytes":r.sent_bytes}),
            );
            f.history.truncate(20);
            f.requested = false;
            if r.ok {
                f.bytes = Some(r.bytes);
                f.files = Some(r.files)
            }
        }
        p.revision = random_token(12);
        s.store
            .update_managed(&d, &p.seal(&s).map_err(|_| conflict)?, d.secret.as_deref())
            .map_err(|_| conflict)?;
        return Ok(Json(json!({"ok":true})));
    }
    let folders: Vec<_> = p
        .folders
        .iter()
        .filter(|f| p.enabled && f.enabled && (body.manual || due(f, &timing)))
        .map(|f| json!({"id":f.id,"subdir":f.subdir,"exclude":f.exclude}))
        .collect();
    Ok(Json(json!({"revision":p.revision,"folders":folders})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 多个计划复用本次请求内的设备分组() {
        let (_dir, state, dest) = crate::web::api::tests::test_state();
        let store = &state.store;
        let add = |name: &str| {
            let id = store
                .insert_job(
                    name, true, "mirror", dest, "/backup", None, None, "{}", None,
                )
                .unwrap();
            store.manage(id, name, "test").unwrap();
            id
        };
        let first = add("主机");
        let second = add("笔记本");
        let mut groups = ManagedByJob::default();
        assert_eq!(groups.for_job(store, first).unwrap()[0].name, "主机");
        store.manage(second, "新增设备", "test").unwrap();
        // 同一请求不再查询，下一请求立即可见。
        let rows = groups.for_job(store, second).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "笔记本");
        assert_eq!(
            ManagedByJob::default()
                .for_job(store, second)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn 目录继承设备周期并支持单次请求() {
        let mut f = Folder {
            id: "folder".into(),
            label: "照片".into(),
            subdir: "D/Photos".into(),
            schedule: String::new(),
            enabled: true,
            requested: false,
            created: now() - 7200,
            last: None,
            ok: None,
            bytes: None,
            files: None,
            exclude: vec![],
            history: vec![],
        };
        assert!(!due(&f, "manual"));
        assert!(due(&f, "*/30 * * * *"));
        f.schedule = "manual".into();
        assert!(!due(&f, "*/30 * * * *"));
        f.requested = true;
        assert!(due(&f, "manual"));
        f.requested = false;
        f.schedule = "0 * * * *".into();
        assert!(due(&f, "manual"));
        f.last = Some(now() + 1);
        assert!(!due(&f, "manual"));
        assert!(schedule("0 4 * * *", false).is_ok());
        assert!(schedule("随意", true).is_err());
    }
}
