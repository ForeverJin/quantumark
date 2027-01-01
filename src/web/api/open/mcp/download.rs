// MCP 只授权单个文件。PC 用本机生成的一次性凭据领取，CD2 地址和凭据始终留在服务端。
use super::*;
use crate::destination::{DestError, RemoteEntry};
use axum::body::Body;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Mutex, time::Instant};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

const TTL: Duration = Duration::from_secs(600);

struct Approval {
    key_id: i64,
    expires: Instant,
    path: String,
    config: String,
    size: i64,
    sha1: String,
}

#[derive(Default)]
pub struct Pending {
    approvals: Mutex<HashMap<String, Approval>>,
    last_stat: AsyncMutex<Option<Instant>>,
    transfer: AsyncMutex<()>,
}

fn check(
    state: &AppState,
    key: &AccessKey,
    path: &str,
) -> Result<(DestinationRow, DestConfig), Error> {
    let Grant::Managed {
        cloud: Some(scope), ..
    } = &key.grant
    else {
        return Err(denied());
    };
    let (row, cfg) = cloud::connection(state, scope).map_err(|_| denied())?;
    if !scope.download
        || !cloud::allowed(&cfg.root, path)
        || !scope
            .roots
            .iter()
            .any(|r| path != r && path_within_root(path, r))
        || path.to_ascii_lowercase().ends_with(".bmpart")
    {
        return Err(denied());
    }
    Ok((row, cfg))
}

fn busy() -> Error {
    Error(
        StatusCode::TOO_MANY_REQUESTS,
        "云盘下载繁忙或处于风控冷却期，请稍后重试".into(),
    )
}

fn unavailable() -> Error {
    Error(
        StatusCode::BAD_GATEWAY,
        "无法下载，请检查 CD2 连接、文件路径和读取权限".into(),
    )
}

fn destination(
    state: &AppState,
    row: &DestinationRow,
    cfg: &DestConfig,
    policy: &Policy,
) -> Result<Cd2Destination, Error> {
    if get_cooldown(&state.store).is_some_and(|t| t > now()) {
        return Err(busy());
    }
    let secret = decrypt_secret(&state.sealer, row).map_err(|_| unavailable())?;
    Cd2Destination::new(&cfg.address, secret, &cfg.root, policy).map_err(|_| unavailable())
}

fn failed(state: &AppState, err: DestError) -> Error {
    match err {
        DestError::RiskControl(_) => {
            crate::runner::set_cooldown(
                &state.store,
                now() + state.store.policy().cooldown_minutes as i64 * 60,
            );
            busy()
        }
        DestError::NotFound(_) => missing(),
        _ => unavailable(),
    }
}

pub(super) async fn prepare(state: &AppState, key: &AccessKey, args: &Value) -> Reply {
    let path = args["path"].as_str().ok_or_else(denied)?;
    let (row, cfg) = check(state, key, path)?;
    let fingerprint = args["fingerprint"].as_str().unwrap_or_default();
    if !valid_secret(fingerprint) {
        return Err("请提供下载助手生成的 64 位十六进制指纹".to_string().into());
    }
    // 每次构造的新客户端有自己的闸门，额外限制各密钥之间按路径查询的频率。
    let policy = state.store.policy();
    let mut last = state
        .cloud_downloads
        .last_stat
        .try_lock()
        .map_err(|_| busy())?;
    if last.is_some_and(|t| t.elapsed() < Duration::from_millis(policy.rpc_gap_ms)) {
        return Err(busy());
    }
    let dest = destination(state, &row, &cfg, &policy)?;
    *last = Some(Instant::now());
    let entry = dest
        .stat(path)
        .await
        .map_err(|e| failed(state, e))?
        .ok_or_else(missing)?;
    state
        .cloud_downloads
        .approve(key.id, row.config_json, path, fingerprint, entry)
}

impl Pending {
    fn approve(
        &self,
        key_id: i64,
        config: String,
        path: &str,
        fingerprint: &str,
        entry: RemoteEntry,
    ) -> Reply {
        if entry.is_dir || entry.size < 0 || path.rsplit('/').next() != Some(&entry.name) {
            return Err(conflict("请指定单个普通文件的准确路径"));
        }
        let sha1 = entry
            .sha1
            .filter(|v| v.len() == 40 && v.bytes().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| conflict("CD2 未提供有效的文件 SHA-1，无法校验，已停止下载"))?
            .to_ascii_lowercase();
        let now = Instant::now();
        let mut pending = self.approvals.lock().unwrap();
        pending.retain(|_, a| a.expires > now);
        let fingerprint = fingerprint.to_ascii_lowercase();
        if pending.contains_key(&fingerprint) || pending.len() >= 128 {
            return Err(conflict("指纹已使用或等待下载的请求过多，请稍后重新申请"));
        }
        let result = json!({"state":"awaiting_download","path":path,"name":entry.name,
            "size":entry.size,"sha1":sha1,"fingerprint":fingerprint,"expires_in":TTL.as_secs()});
        pending.insert(
            fingerprint,
            Approval {
                key_id,
                expires: now + TTL,
                path: path.to_owned(),
                config,
                size: entry.size,
                sha1,
            },
        );
        Ok(Json(result))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Claim {
    secret: String,
    path: String,
    size: i64,
    sha1: String,
}

fn take(state: &AppState, b: Claim) -> Result<(Approval, DestinationRow, DestConfig), Error> {
    let fingerprint = hex::encode(Sha256::digest(b.secret.as_bytes()));
    let a = state
        .cloud_downloads
        .approvals
        .lock()
        .unwrap()
        .remove(&fingerprint)
        .filter(|a| {
            a.expires > Instant::now()
                && a.path == b.path
                && a.size == b.size
                && a.sha1.eq_ignore_ascii_case(&b.sha1)
        })
        .ok_or_else(denied)?;
    let key = state.store.access_key(a.key_id).ok_or_else(denied)?;
    let (row, cfg) = check(state, &key, &a.path)?;
    if row.config_json != a.config {
        return Err(conflict("目的地已变化，请重新申请下载"));
    }
    Ok((a, row, cfg))
}

pub(super) async fn redeem(
    State(s): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(b): Json<Claim>,
) -> Result<Response, Error> {
    if !private(peer.ip()) || headers.contains_key(header::ORIGIN) || !valid_secret(&b.secret) {
        return Err(denied());
    }
    let (a, row, cfg) = take(&s, b)?;
    let dest = destination(&s, &row, &cfg, &s.store.policy())?;
    stream(s, Arc::new(dest), a).await
}

// 有界管道将 Destination 的写入端接到 HTTP，客户端断开就丢弃下载协程，不在 NAS 暂存。
async fn stream(
    state: Arc<AppState>,
    dest: Arc<dyn Destination>,
    a: Approval,
) -> Result<Response, Error> {
    let (tx, mut rx) = mpsc::channel(2);
    let size = a.size;
    tokio::spawn(async move {
        let Ok(_guard) = state.cloud_downloads.transfer.try_lock() else {
            let _ = tx.send(Err(busy())).await;
            return;
        };
        let (mut reader, writer) = tokio::io::duplex(128 * 1024);
        let download = dest.download(
            &a.path,
            Box::new(writer),
            Default::default(),
            Default::default(),
        );
        let forward = async {
            let mut sent = 0;
            loop {
                let mut buf = bytes::BytesMut::with_capacity(128 * 1024);
                let n = reader
                    .read_buf(&mut buf)
                    .await
                    .map_err(|_| DestError::Other("读取下载流失败".into()))?;
                if n == 0 {
                    return Ok(());
                }
                sent += n as u64;
                if sent > size as u64 {
                    return Err(DestError::Other("文件超过预期大小".into()));
                }
                // 客户端挂起时释放唯一的传输名额。
                tokio::time::timeout(Duration::from_secs(180), tx.send(Ok(buf.freeze())))
                    .await
                    .map_err(|_| DestError::Other("等待电脑接收超时".into()))?
                    .map_err(|_| DestError::Other("电脑已断开".into()))?;
            }
        };
        let result = tokio::select! {
            _ = tx.closed() => return,
            result = async { tokio::try_join!(download, forward) } => result,
        };
        let error = match result {
            Ok((n, ())) if n == size as u64 => return,
            Ok(_) => conflict("文件大小已变化，请重新申请下载"),
            Err(e) => failed(&state, e),
        };
        // 队列已满时，关闭发送端同样会令响应短于声明的长度。
        let _ = tx.try_send(Err(error));
    });
    // 首块之前的错误仍可返回 HTTP 错误码；中途失败则中断响应，电脑另行校验摘要。
    let first = rx.recv().await.transpose()?;
    if first.is_none() && size != 0 {
        return Err(unavailable());
    }
    let chunks = tokio_stream::iter(first.map(Ok))
        .chain(ReceiverStream::new(rx))
        .map(|r| r.map_err(|_| std::io::Error::other("下载中断")));
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_LENGTH, &size.to_string()),
        ],
        Body::from_stream(chunks),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{jobs::fake::FakeDest, web::api::tests::test_state};
    use axum::body::to_bytes;

    const PATH: &str = "/115open/backup/电影/测试.mp4";

    fn claim() -> Claim {
        Claim {
            secret: "b".repeat(64),
            path: PATH.into(),
            size: 3,
            sha1: "a".repeat(40),
        }
    }

    #[tokio::test]
    async fn 领取绑定文件且只用一次_过期撤销均拒绝() {
        let (_dir, state, id) = test_state();
        let grant = Grant::Managed {
            device_ids: Default::default(),
            permissions: Default::default(),
            cloud: Some(CloudBrowse {
                destination_id: id,
                roots: ["/115open/backup".into()].into(),
                download: true,
                upload_roots: Default::default(),
                overwrite: false,
            }),
        };
        let key_id = state
            .store
            .add_access_key("下载", &grant, false, "测试密文", "abcd")
            .unwrap();
        let cfg = state
            .store
            .get_destination(id)
            .unwrap()
            .unwrap()
            .config_json;
        let fingerprint = hex::encode(Sha256::digest(claim().secret.as_bytes()));
        let approve = |sha1: Option<String>| {
            state.cloud_downloads.approve(
                key_id,
                cfg.clone(),
                PATH,
                &fingerprint,
                RemoteEntry {
                    name: "测试.mp4".into(),
                    size: 3,
                    sha1,
                    is_dir: false,
                    write_time: None,
                },
            )
        };
        assert!(approve(None).is_err());
        assert!(approve(Some("x".repeat(40))).is_err());
        let grant_file = || approve(Some("A".repeat(40))).ok().unwrap().0;
        let v = grant_file();
        assert_eq!(v["sha1"], claim().sha1);
        assert!(!v.to_string().contains(&claim().secret));
        assert!(approve(Some(claim().sha1)).is_err());
        assert!(take(&state, claim()).is_ok());
        assert!(take(&state, claim()).is_err());
        grant_file();
        assert!(
            take(
                &state,
                Claim {
                    path: "/115open/backup/其他.mp4".into(),
                    ..claim()
                }
            )
            .is_err()
        );
        grant_file();
        state
            .cloud_downloads
            .approvals
            .lock()
            .unwrap()
            .get_mut(&fingerprint)
            .unwrap()
            .expires = Instant::now();
        assert!(take(&state, claim()).is_err());
        grant_file();
        state.store.revoke_access_key(key_id).unwrap();
        assert!(take(&state, claim()).is_err());
    }

    fn approval(size: i64) -> Approval {
        Approval {
            key_id: 1,
            expires: Instant::now() + TTL,
            path: PATH.into(),
            config: String::new(),
            size,
            sha1: claim().sha1,
        }
    }

    #[tokio::test]
    async fn 下载流覆盖空文件和跨缓冲区文件_无列目录() {
        let (_dir, state, _) = test_state();
        let state = Arc::new(state);
        let dest = Arc::new(FakeDest::new());
        for size in [0, 1, 1024 * 1024 + 7] {
            let bytes = vec![123; size];
            dest.put(PATH, &bytes);
            let response = stream(state.clone(), dest.clone(), approval(size as i64))
                .await
                .ok()
                .unwrap();
            assert_eq!(response.headers()[header::CONTENT_LENGTH], size.to_string());
            assert_eq!(to_bytes(response.into_body(), size).await.unwrap(), bytes);
        }
        assert_eq!(dest.list_count(), 0);
        assert_eq!(dest.downloads.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn 下载拒绝并发_中断报告错误_风控写入冷却() {
        let (_dir, state, _) = test_state();
        let state = Arc::new(state);
        let dest = Arc::new(FakeDest::new());
        let guard = state.cloud_downloads.transfer.lock().await;
        let err = stream(state.clone(), dest.clone(), approval(1))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::TOO_MANY_REQUESTS);
        drop(guard);
        dest.put(PATH, b"x");
        let r = stream(state.clone(), dest.clone(), approval(2))
            .await
            .ok()
            .unwrap();
        assert!(to_bytes(r.into_body(), 2).await.is_err());
        *dest.risk_on.lock().unwrap() = Some(PATH.into());
        let err = stream(state.clone(), dest, approval(1)).await.unwrap_err();
        assert_eq!(err.0, StatusCode::TOO_MANY_REQUESTS);
        assert!(get_cooldown(&state.store).unwrap() > now());
    }
}
