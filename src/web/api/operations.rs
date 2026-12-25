//! 运维 API。会话、通知目标与演练密钥均不回显。
use super::*;
use crate::alerts::{self as notify, Channel};
pub(super) fn device(headers: &HeaderMap) -> String {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let label = |list: &[(&str, &'static str)], fallback: &'static str| {
        list.iter()
            .find(|(id, _)| ua.contains(id))
            .map_or(fallback, |(_, name)| *name)
    };
    let os = label(
        &[
            ("Windows", "Windows"),
            ("Android", "Android"),
            ("iPhone", "iPhone"),
            ("iPad", "iPad"),
            ("Macintosh", "macOS"),
            ("Linux", "Linux"),
        ],
        "未知系统",
    );
    let client = label(
        &[
            ("Edg/", "Edge"),
            ("Firefox/", "Firefox"),
            ("Chrome/", "Chrome"),
            ("Safari/", "Safari"),
        ],
        "其他客户端",
    );
    format!("{os} · {client}")
}
pub async fn sessions(State(s): State<Arc<AppState>>, h: HeaderMap) -> ApiResult<Json<Value>> {
    let token = cookie_value(&h, "qm_session").ok_or("登录已失效")?;
    let items=s.store.sessions(&token,now()-crate::web::SESSION_IDLE_SECS)?.into_iter()
        .map(|(device,at,current)|json!({"device":device,"last_seen":fmt_ts(at),"current":current})).collect::<Vec<_>>();
    Ok(Json(json!({"items":items})))
}
pub async fn sign_out_others(
    State(s): State<Arc<AppState>>,
    h: HeaderMap,
) -> ApiResult<Json<Value>> {
    let token = cookie_value(&h, "qm_session").ok_or("登录已失效")?;
    Ok(Json(json!({"removed":s.store.sign_out_others(&token)?})))
}
pub async fn alerts(State(s): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let cfg = notify::load(&s.store, &s.sealer)?;
    Ok(Json(
        json!({"days":s.store.health_days(),"kind":cfg.as_ref().map(|c|&c.kind),
      "suffix":cfg.as_ref().map(|c|c.endpoint.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect::<String>()),
      "last":s.store.get_setting("alert_result")?}),
    ))
}
#[derive(Deserialize)]
pub struct Settings {
    days: i64,
    kind: String,
    #[serde(default)]
    endpoint: String,
    #[serde(default)]
    chat: String,
}
pub async fn save_alerts(
    State(s): State<Arc<AppState>>,
    Json(input): Json<Settings>,
) -> ApiResult<Json<Value>> {
    if !(1..=365).contains(&input.days) {
        return Err("健康检查应为 1 至 365 天".into());
    }
    let mut changed = true;
    let secret = if input.kind == "off" {
        None
    } else if input.endpoint.is_empty()
        && input.chat.is_empty()
        && notify::load(&s.store, &s.sealer)?.is_some_and(|c| c.kind == input.kind)
    {
        changed = false;
        s.store.alerts_secret()?
    } else {
        let cfg = Channel {
            kind: input.kind,
            endpoint: input.endpoint,
            chat: input.chat,
        };
        cfg.validate()?;
        Some(
            s.sealer
                .seal(&serde_json::to_string(&cfg).map_err(|_| "通知配置错误")?)?,
        )
    };
    s.store.save_alerts(input.days, secret.as_deref())?;
    if changed {
        s.store.delete_setting("alert_result")?;
    }
    alerts(State(s)).await
}
pub async fn test(State(s): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    notify::deliver(&s.store, &s.sealer, "通知测试").await?;
    Ok(Json(json!({"ok":true})))
}
fn inspect(s: &AppState, id: i64) -> ApiResult<Value> {
    let job = s.store.get_job(id)?.ok_or("任务不存在")?;
    let samples = crate::drill::samples(&s.store, &job)?;
    let (days, next, last, result) = s.store.drill_status(id)?;
    Ok(
        json!({"name":job.name,"days":days,"enabled":job.enabled,"next":next.map(fmt_ts),"last":last.map(fmt_ts),"result":result,
        "count":samples.len(),"bytes":samples.iter().map(|v|v.size().max(0) as u64).sum::<u64>(),
        "encrypted":samples.iter().any(crate::drill::Sample::encrypted)}),
    )
}
pub async fn drill(State(s): State<Arc<AppState>>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let mut v = inspect(&s, id)?;
    v["active"] = json!(s.runner.is_active(id).await);
    v["drilling"] = json!(s.runner.has_trigger(id, "drill").await);
    Ok(Json(v))
}
pub async fn stop(State(s): State<Arc<AppState>>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    s.runner.stop_drill(id).await?;
    Ok(Json(json!({"ok":true})))
}
#[derive(Deserialize)]
pub struct Interval {
    days: i64,
}
pub async fn schedule(
    State(s): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<Interval>,
) -> ApiResult<Json<Value>> {
    let v = inspect(&s, id)?;
    if input.days != 0 && (v["encrypted"] == true || v["count"] == 0) {
        return Err("请先完成未加密的备份，加密文件仅支持手动演练".into());
    }
    s.store.plan_drill(id, input.days)?;
    Ok(Json(json!({"ok":true})))
}
#[derive(Deserialize)]
pub struct Start {
    #[serde(default)]
    identity: String,
}
pub async fn start(
    State(s): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(input): Json<Start>,
) -> ApiResult<Json<Value>> {
    let v = inspect(&s, id)?;
    if v["count"] == 0 {
        return Err("暂无备份记录".into());
    }
    if input.identity.len() > 16384 || (v["encrypted"] == true && input.identity.trim().is_empty())
    {
        return Err("请检查 age 私钥".into());
    }
    s.runner.enqueue_drill(id, input.identity, false).await?;
    Ok(Json(json!({"ok":true})))
}
