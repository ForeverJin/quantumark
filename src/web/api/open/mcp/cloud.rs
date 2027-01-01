// 密钥不保存 CD2 凭据，浏览、下载和上传时重新核对目的地边界。
use super::*;
use crate::destination::{DestError, RemoteEntry, join_path};
use std::time::Instant;

fn component(s: &str) -> bool {
    !s.is_empty()
        && s.trim() == s
        && !matches!(s, "." | "..")
        && !s.contains(['/', '\\'])
        && !s.chars().any(char::is_control)
}

pub(super) fn allowed(root: &str, path: &str) -> bool {
    path.strip_prefix('/')
        .is_some_and(|p| p.split('/').all(component))
        && path_within_root(path, root)
        && !manifest::is_reserved_path(root, path)
}

pub(super) fn connection(
    state: &AppState,
    scope: &CloudBrowse,
) -> ApiResult<(DestinationRow, DestConfig)> {
    let row = state
        .store
        .get_destination(scope.destination_id)?
        .ok_or("目的地不存在")?;
    let cfg = row.config()?;
    if scope.roots.len() > 64
        || scope.upload_roots.len() > 64
        || scope.roots.is_empty() && (scope.download || scope.upload_roots.is_empty())
        || scope.overwrite && scope.upload_roots.is_empty()
        || !scope
            .roots
            .iter()
            .chain(&scope.upload_roots)
            .all(|p| allowed(&cfg.root, p))
    {
        return Err(
            "请填写目的地根路径内的 1 到 64 个完整目录，避开保留目录、空路径段和相对路径".into(),
        );
    }
    Ok((row, cfg))
}

pub(in crate::web::api::open) fn validate_cloud(
    state: &AppState,
    scope: &CloudBrowse,
) -> ApiResult<()> {
    connection(state, scope).map(|_| ())
}

fn page_result(mut entries: Vec<RemoteEntry>, root: &str, path: &str, page: u64) -> Value {
    const SIZE: usize = 200;
    entries.retain(|e| {
        component(&e.name)
            && allowed(root, &join_path(path, &e.name))
            && (e.is_dir || !e.name.ends_with(".bmpart"))
    });
    entries.sort_unstable_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));
    let total = entries.len();
    let start = usize::try_from(page - 1)
        .unwrap_or(usize::MAX)
        .saturating_mul(SIZE)
        .min(total);
    let items: Vec<_> = entries
        .into_iter()
        .skip(start)
        .take(SIZE)
        .map(|e| {
            json!({
                "path":join_path(path,&e.name),"name":e.name,"is_dir":e.is_dir,
                "size":e.size,"write_time":e.write_time
            })
        })
        .collect();
    json!({"path":path,"page":page,"total":total,"items":items,
        "next_page":(start+items.len()<total).then_some(page+1)})
}

pub(super) async fn browse(state: &AppState, scope: &CloudBrowse, args: &Value) -> Reply {
    let (row, cfg) = connection(state, scope).map_err(|_| denied())?;
    let Some(path) = args["path"].as_str() else {
        if args.get("page").is_some() {
            return Err(Error(StatusCode::BAD_REQUEST, "翻页时请指定目录".into()));
        }
        return Ok(Json(json!({"roots":scope.roots})));
    };
    if !allowed(&cfg.root, path) || !scope.roots.iter().any(|r| path_within_root(path, r)) {
        return Err(denied());
    }
    // 多个密钥共享列目录间隔，繁忙时直接返回，避免堆积请求。
    static LAST: tokio::sync::Mutex<Option<Instant>> = tokio::sync::Mutex::const_new(None);
    let busy = || {
        Error(
            StatusCode::TOO_MANY_REQUESTS,
            "云盘浏览繁忙或处于风控冷却期，请稍后再试".into(),
        )
    };
    let mut last = LAST.try_lock().map_err(|_| busy())?;
    let policy = state.store.policy();
    if get_cooldown(&state.store).is_some_and(|t| t > now())
        || last.is_some_and(|t| {
            t.elapsed() < Duration::from_millis(policy.list_gap_ms.max(policy.rpc_gap_ms))
        })
    {
        return Err(busy());
    }
    let unavailable = || {
        Error(
            StatusCode::BAD_GATEWAY,
            "无法浏览，请检查目录和目的地的列目录权限".into(),
        )
    };
    let secret = decrypt_secret(&state.sealer, &row).map_err(|_| unavailable())?;
    let dest =
        Cd2Destination::new(&cfg.address, secret, &cfg.root, &policy).map_err(|_| unavailable())?;
    *last = Some(Instant::now());
    let entries = match dest.list_dir(path).await {
        Ok(entries) => entries,
        Err(DestError::RiskControl(_)) => {
            crate::runner::set_cooldown(&state.store, now() + policy.cooldown_minutes as i64 * 60);
            return Err(busy());
        }
        Err(_) => return Err(unavailable()),
    };
    Ok(Json(page_result(
        entries,
        &cfg.root,
        path,
        args["page"].as_u64().unwrap_or(1),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 浏览逐层分页并跳过保留目录和临时文件() {
        let dest = crate::jobs::fake::FakeDest::new();
        dest.put("/盘/quantumark/config/manifest", b"x");
        dest.put("/盘/上传.bmpart", b"x");
        dest.put("/盘/照片/子目录/a", b"x");
        for i in 0..200 {
            dest.put(&format!("/盘/{i:03}"), b"ok");
        }
        let entries = dest.list_dir("/盘").await.unwrap();
        let first = page_result(entries.clone(), "/盘", "/盘", 1);
        assert_eq!(first["total"], 201);
        assert_eq!(first["next_page"], 2);
        assert_eq!(first["items"][0]["path"], "/盘/照片");
        assert_eq!(first["items"][0]["is_dir"], true);
        let second = page_result(entries, "/盘", "/盘", 2);
        assert!(second["next_page"].is_null());
        assert_eq!(second["items"][0]["name"], "199");
        assert_eq!(second["items"][0]["size"], 2);
        assert_eq!(dest.list_count(), 1);
    }
}
