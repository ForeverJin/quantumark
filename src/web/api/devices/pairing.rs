// Windows 生成设备密钥，只把指纹交给 Agent。授权在内存短暂保留，领取时再次核对权限及范围。
use super::*;
use crate::store::access::{AccessKey, Permission};
use sha2::{Digest, Sha256};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

struct Approval {
    key_id: i64,
    expires: Instant,
    config: Value,
    previous: Option<String>,
}

#[derive(Default)]
pub struct Pending(Mutex<BTreeMap<(i64, String), Approval>>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::web::api) struct Request {
    mount: String,
    roots: Vec<String>,
    fingerprint: String,
    #[serde(default)]
    replace: bool,
}

fn check(s: &AppState, key: &AccessKey, id: i64) -> Result<(Managed, Profile), open::Error> {
    if !key.permits(Permission::Pair) {
        return Err(open::denied());
    }
    let (d, p) = agent::load(s, key, id)?;
    if p.platform != "windows" || p.folders.iter().any(|f| f.transfer) {
        return Err(open::conflict(
            "仅支持无转存目录的 Windows 电脑，转存授权请在网页核对",
        ));
    }
    Ok((d, p))
}

// 主机可能使用桌面保存凭据时的别名，不能因此丢掉共享名后的中转子目录。
fn share_path(unc: &str) -> Result<&str, String> {
    let (host, path) = unc
        .trim_start_matches('\\')
        .split_once('\\')
        .ok_or("共享根缺少共享名")?;
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err("共享主机请填写主机名或 IPv4，不能包含凭据".into());
    }
    Ok(path)
}

pub(super) fn configured_share(s: &AppState) -> Result<Option<String>, String> {
    s.config
        .smb_share
        .as_deref()
        .map(|raw| {
            let unc = plan::windows_share(raw)?;
            share_path(&unc)?;
            Ok(unc)
        })
        .transpose()
}

fn check_mount(s: &AppState, mount: &str) -> Result<(), String> {
    let path = share_path(mount)?;
    if let Some(expected) = configured_share(s)? {
        if !path.eq_ignore_ascii_case(share_path(&expected)?) {
            return Err("共享名或中转子目录与 NAS 配置不符，请核对 get_device 的 smb_share，勿添加计划名或设备名".into());
        }
    }
    Ok(())
}

pub(in crate::web::api) fn authorize(
    s: &AppState,
    key: &AccessKey,
    id: i64,
    b: Request,
) -> open::Reply {
    let (d, p) = check(s, key, id)?;
    if d.secret.is_some() && !b.replace {
        return Err(open::conflict(
            "设备已配对，确认领取新脚本会撤销旧密钥后再指定 replace=true",
        ));
    }
    if !open::valid_secret(&b.fingerprint) {
        return Err("请提供 Windows 配对助手生成的指纹".to_string().into());
    }
    let config = install_config(s, &d, &p, b.mount, b.roots)?;
    check_mount(s, config["mount"].as_str().unwrap_or_default())?;
    let now = Instant::now();
    let mut pending = s.windows_pairings.0.lock().unwrap();
    pending.retain(|_, a| a.expires > now);
    let idx = (id, b.fingerprint.to_ascii_lowercase());
    if pending.contains_key(&idx) || pending.len() >= 128 {
        return Err(open::conflict(
            "指纹已使用或等待领取的请求过多，请稍后重新配对",
        ));
    }
    let roots: Vec<_> = config["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| p.source(r.as_str().unwrap()))
        .collect();
    let result = json!({"device_id":id,"mount":config["mount"],"queue":config["queue"],"roots":roots,"expires_in":600,
        "state":"awaiting_download","requires_install":true,"replaces_key":d.secret.is_some()});
    pending.insert(
        idx,
        Approval {
            key_id: key.id,
            expires: now + Duration::from_secs(600),
            config,
            previous: d.secret,
        },
    );
    Ok(Json(result))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    secret: String,
}

pub async fn redeem(
    State(s): State<Arc<AppState>>,
    Path(id): Path<i64>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(b): Json<Claim>,
) -> Result<Json<Value>, StatusCode> {
    if !open::private(addr.ip())
        || headers.contains_key(header::ORIGIN)
        || !open::valid_secret(&b.secret)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let fingerprint = hex::encode(Sha256::digest(b.secret.as_bytes()));
    let a = s
        .windows_pairings
        .0
        .lock()
        .unwrap()
        .remove(&(id, fingerprint))
        .filter(|a| a.expires > Instant::now())
        .ok_or(StatusCode::FORBIDDEN)?;
    let k = s.store.access_key(a.key_id).ok_or(StatusCode::FORBIDDEN)?;
    let (d, p) = check(&s, &k, id).map_err(|_| StatusCode::FORBIDDEN)?;
    let roots = a.config["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| p.source(r.as_str().unwrap()))
        .collect();
    let current = install_config(
        &s,
        &d,
        &p,
        a.config["mount"].as_str().unwrap().to_owned(),
        roots,
    )
    .map_err(|_| StatusCode::CONFLICT)?;
    if current != a.config || d.secret != a.previous {
        return Err(StatusCode::CONFLICT);
    }
    finish_install(&s, d, p, &current, &b.secret).map_err(|_| StatusCode::CONFLICT)
}
