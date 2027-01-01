// 手动上传只使用短期内存授权。助手先发相对路径及摘要，正文只包含需要写入的文件。
use super::*;
use crate::destination::{
    DestError, RemoteEntry, StagedUpload, UploadRequest, join_path, split_path,
};
use axum::body::Body;
use http_body_util::BodyExt;
use sha1::{Digest, Sha1};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use tokio::io::AsyncWriteExt;

const TTL: Duration = Duration::from_secs(600);

#[derive(Default)]
pub struct Uploads {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

struct Session {
    key_id: i64,
    destination: i64,
    config: String,
    root: String,
    path: String,
    folder: bool,
    overwrite: bool,
    progress: Mutex<Progress>,
    bytes: AtomicU64,
}

struct Progress {
    state: &'static str,
    updated: Instant,
    batch: Option<Batch>,
    batch_size: u64,
    sent: u64,
    uploaded: usize,
    skipped: usize,
    dirs: usize,
}

impl Session {
    fn status(&self) -> Value {
        let p = self.progress.lock().unwrap();
        let n = self.bytes.load(Ordering::Relaxed);
        let speed = if p.state == "receiving" {
            (n as f64 / p.updated.elapsed().as_secs_f64().max(0.1)) as u64
        } else {
            0
        };
        json!({"state":p.state,"path":self.path,"folder":self.folder,"overwrite":self.overwrite,
            "uploaded":p.uploaded,"skipped":p.skipped,"directories":p.dirs,"uploaded_bytes":p.sent,
            "batch_bytes":p.batch_size,"batch_done":n,"bytes_per_second":speed,
            "percent":if p.batch_size>0 { n.saturating_mul(100)/p.batch_size } else if p.state=="complete"{100}else{0}})
    }

    fn alive(&self) -> bool {
        let p = self.progress.lock().unwrap();
        matches!(p.state, "checking" | "receiving" | "verifying") || p.updated.elapsed() < TTL
    }

    fn begin(&self, expected: &str, state: &'static str) -> Result<Step<'_>, Error> {
        let mut p = self.progress.lock().unwrap();
        if p.state != expected || p.updated.elapsed() >= TTL {
            return Err(conflict("上传已过期或阶段不匹配，请核对进度"));
        }
        p.state = state;
        p.updated = Instant::now();
        self.bytes.store(0, Ordering::Relaxed);
        Ok(Step(self))
    }
}

// 请求断开、校验失败或被取消后不能重放同一批。
struct Step<'a>(&'a Session);
impl Drop for Step<'_> {
    fn drop(&mut self) {
        let mut p = self.0.progress.lock().unwrap();
        if matches!(p.state, "checking" | "receiving" | "verifying") {
            p.state = "failed";
            p.updated = Instant::now();
            p.batch = None;
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    path: String,
    folder: bool,
    overwrite: bool,
    files: Vec<Item>,
    last: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    relative: String,
    size: u64,
    sha1: String,
    #[serde(default)]
    dir: bool,
}

struct File {
    path: String,
    size: u64,
    sha1: String,
    previous: Option<RemoteEntry>,
}

struct Batch {
    id: String,
    files: Vec<File>,
    last: bool,
}

fn in_scope(scope: &CloudBrowse, root: &str, path: &str, folder: bool) -> bool {
    path.len() <= 4096
        && cloud::allowed(root, path)
        && !path
            .split('/')
            .any(|p| p.to_ascii_lowercase().ends_with(".bmpart"))
        && scope
            .upload_roots
            .iter()
            .any(|r| (folder || path != r) && path_within_root(path, r))
}

fn check(
    s: &AppState,
    k: &AccessKey,
    path: &str,
    folder: bool,
    overwrite: bool,
) -> Result<(DestinationRow, DestConfig), Error> {
    let Grant::Managed {
        cloud: Some(scope), ..
    } = &k.grant
    else {
        return Err(denied());
    };
    let (row, cfg) = cloud::connection(s, scope).map_err(|_| denied())?;
    if !in_scope(scope, &cfg.root, path, folder) || (overwrite && !scope.overwrite) {
        return Err(denied());
    }
    Ok((row, cfg))
}

pub(super) fn tool(s: &AppState, k: &AccessKey, name: &str, args: &Value) -> Reply {
    let fingerprint = args["fingerprint"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !valid_secret(&fingerprint) {
        return Err("请提供上传助手生成的公开指纹".to_string().into());
    }
    let mut entries = s.cloud_uploads.sessions.lock().unwrap();
    entries.retain(|_, v| v.alive());
    if name == "get_upload_status" {
        let session = entries
            .get(&fingerprint)
            .filter(|v| v.key_id == k.id)
            .ok_or_else(missing)?;
        return Ok(Json(session.status()));
    }
    let path = args["path"].as_str().ok_or_else(denied)?;
    let folder = args["folder"].as_bool().unwrap_or(false);
    let overwrite = args["overwrite"].as_bool().unwrap_or(false);
    let (row, cfg) = check(s, k, path, folder, overwrite)?;
    if entries.len() >= 128 || entries.contains_key(&fingerprint) {
        return Err(conflict("指纹已使用或上传会话过多，请稍后重新申请"));
    }
    entries.insert(
        fingerprint.clone(),
        Arc::new(Session {
            key_id: k.id,
            destination: row.id,
            config: row.config_json,
            root: cfg.root,
            path: path.into(),
            folder,
            overwrite,
            bytes: AtomicU64::new(0),
            progress: Mutex::new(Progress {
                state: "waiting",
                updated: Instant::now(),
                batch: None,
                batch_size: 0,
                sent: 0,
                uploaded: 0,
                skipped: 0,
                dirs: 0,
            }),
        }),
    );
    Ok(Json(
        json!({"state":"awaiting_upload","fingerprint":fingerprint,"path":path,
        "folder":folder,"overwrite":overwrite,"expires_in":TTL.as_secs()}),
    ))
}

fn session(s: &AppState, peer: SocketAddr, h: &HeaderMap) -> Result<Option<Arc<Session>>, Error> {
    if !private(peer.ip()) || h.contains_key(header::ORIGIN) {
        return Err(denied());
    }
    let secret = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| valid_secret(v))
        .ok_or_else(denied)?;
    let fingerprint = hex::encode(Sha256::digest(format!("upload:{secret}").as_bytes()));
    Ok(s.cloud_uploads
        .sessions
        .lock()
        .unwrap()
        .get(&fingerprint)
        .cloned())
}

fn busy() -> Error {
    Error(
        StatusCode::TOO_MANY_REQUESTS,
        "备份、恢复或上传繁忙，或处于风控冷却期".into(),
    )
}
fn unavailable() -> Error {
    Error(
        StatusCode::BAD_GATEWAY,
        "云端上传或校验失败，请核对 CD2 权限和文件状态".into(),
    )
}
fn failed(s: &AppState, e: DestError) -> Error {
    if e.abort_run() {
        crate::runner::set_cooldown(
            &s.store,
            now() + s.store.policy().cooldown_minutes as i64 * 60,
        );
        busy()
    } else {
        unavailable()
    }
}

fn recheck(s: &AppState, a: &Session) -> Result<(DestinationRow, DestConfig), Error> {
    let k = s.store.access_key(a.key_id).ok_or_else(denied)?;
    let (row, cfg) = check(s, &k, &a.path, a.folder, a.overwrite)?;
    if row.id != a.destination || row.config_json != a.config {
        return Err(denied());
    }
    if get_cooldown(&s.store).is_some_and(|until| until > now()) {
        return Err(busy());
    }
    Ok((row, cfg))
}

fn destination(s: &AppState, a: &Session) -> Result<Cd2Destination, Error> {
    let (row, cfg) = recheck(s, a)?;
    let secret = decrypt_secret(&s.sealer, &row).map_err(|_| unavailable())?;
    Cd2Destination::new(&cfg.address, secret, &cfg.root, &s.store.policy())
        .map_err(|_| unavailable())
}

fn valid_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
fn same(e: &RemoteEntry, size: u64, sha1: &str) -> bool {
    !e.is_dir
        && e.size >= 0
        && e.size as u64 == size
        && valid_sha(sha1)
        && e.sha1
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case(sha1))
}

fn target(a: &Session, item: &Item) -> Result<String, Error> {
    if item.size > i64::MAX as u64
        || if item.dir {
            !a.folder || item.size != 0 || !item.sha1.is_empty()
        } else {
            !valid_sha(&item.sha1)
        }
    {
        return Err("文件大小、类型或 SHA-1 无效".to_string().into());
    }
    if item.relative.is_empty() && a.folder == item.dir {
        return Ok(a.path.clone());
    }
    let path = join_path(&a.path, &item.relative);
    if !a.folder
        || item.relative.starts_with('/')
        || path.len() > 4096
        || !cloud::allowed(&a.root, &path)
        || item
            .relative
            .split('/')
            .any(|p| p.to_ascii_lowercase().ends_with(".bmpart"))
    {
        return Err(denied());
    }
    Ok(path)
}

async fn choose(
    s: &AppState,
    d: &dyn Destination,
    path: &str,
    item: &Item,
    overwrite: bool,
) -> Result<(String, bool, Option<RemoteEntry>), Error> {
    let (parent, name) = split_path(path);
    let mut candidate = path.to_owned();
    for alternate in [false, true] {
        let entry = d.stat(&candidate).await.map_err(|e| failed(s, e))?;
        let Some(entry) = entry else {
            return Ok((candidate, true, None));
        };
        if entry.is_dir || entry.name != split_path(&candidate).1 {
            return Err(conflict("目标是目录或名称不匹配"));
        }
        if same(&entry, item.size, &item.sha1) {
            return Ok((candidate, false, None));
        }
        if overwrite {
            if !entry.sha1.as_deref().is_some_and(valid_sha) {
                return Err(conflict("旧文件缺少 SHA-1，禁止替换"));
            }
            return Ok((candidate, true, Some(entry)));
        }
        if alternate {
            break;
        }
        let i = name.rfind('.').filter(|i| *i > 0).unwrap_or(name.len());
        candidate = join_path(
            &parent,
            &format!("{} ({}){}", &name[..i], &item.sha1[..12], &name[i..]),
        );
    }
    Err(conflict("云端原路径与备用路径均有不同内容"))
}

pub(super) async fn plan(
    State(s): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(b): Json<Plan>,
) -> Reply {
    let Some(a) = session(&s, peer, &headers)? else {
        return Ok(Json(json!({"state":"pending"})));
    };
    if a.path != b.path
        || a.folder != b.folder
        || a.overwrite != b.overwrite
        || !(1..=32).contains(&b.files.len())
        || (!a.folder && (b.files.len() != 1 || !b.last))
    {
        return Err(denied());
    }
    let paths = b
        .files
        .iter()
        .map(|item| target(&a, item))
        .collect::<Result<Vec<_>, _>>()?;
    let _guard = s.runner.try_upload().ok_or_else(busy)?;
    let _step = a.begin("waiting", "checking")?;
    let d = destination(&s, &a)?;
    tokio::time::sleep(Duration::from_millis(s.store.policy().rpc_gap_ms)).await;
    let mut items = vec![];
    let mut files = vec![];
    let mut used = HashSet::new();
    let mut total = 0u64;
    let (mut dirs, mut skipped) = (0, 0);
    for (mut item, path) in b.files.into_iter().zip(paths) {
        item.sha1.make_ascii_lowercase();
        if item.dir {
            recheck(&s, &a)?;
            d.ensure_dir(&path).await.map_err(|e| failed(&s, e))?;
            dirs += 1;
            items.push(json!({"path":path,"send":false,"dir":true}));
            continue;
        }
        let (path, send, previous) = choose(&s, &d, &path, &item, a.overwrite).await?;
        if !used.insert(path.clone()) {
            return Err(conflict("批次内出现重复目标"));
        }
        items.push(json!({"path":path,"send":send,"size":item.size,"sha1":item.sha1}));
        if send {
            total = total
                .checked_add(item.size)
                .filter(|n| *n <= i64::MAX as u64)
                .ok_or_else(denied)?;
            files.push(File {
                path,
                size: item.size,
                sha1: item.sha1,
                previous,
            });
        } else {
            skipped += 1
        }
    }
    let id = random_token(16);
    let mut p = a.progress.lock().unwrap();
    p.updated = Instant::now();
    p.skipped += skipped;
    p.dirs += dirs;
    p.batch_size = total;
    if files.is_empty() {
        p.state = if b.last { "complete" } else { "waiting" };
    } else {
        p.state = "ready";
        p.batch = Some(Batch {
            id: id.clone(),
            files,
            last: b.last,
        });
    }
    Ok(Json(
        json!({"state":p.state,"items":items,"batch":id,"bytes":total}),
    ))
}

// 将一个批次的 HTTP 正文按已授权的长度切开，最多缓存一帧和有界管道。
struct Input {
    body: Body,
    rest: bytes::Bytes,
}

impl Input {
    async fn feed(
        &mut self,
        a: &Session,
        file: &File,
        mut out: tokio::io::DuplexStream,
    ) -> Result<(), Error> {
        let mut remaining = file.size;
        let mut hash = Sha1::new();
        while remaining > 0 {
            if self.rest.is_empty() {
                let frame = tokio::time::timeout(Duration::from_secs(180), self.body.frame())
                    .await
                    .map_err(|_| conflict("接收上传数据超时"))?
                    .ok_or_else(|| conflict("上传数据不足"))?
                    .map_err(|_| conflict("上传已中断"))?;
                self.rest = frame.into_data().map_err(|_| conflict("无效上传数据"))?;
                continue;
            }
            let chunk = self.rest.split_to(self.rest.len().min(remaining as usize));
            out.write_all(&chunk).await.map_err(|_| unavailable())?;
            hash.update(&chunk);
            remaining -= chunk.len() as u64;
            a.bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        if hex::encode(hash.finalize()) != file.sha1 {
            return Err(conflict("上传内容的 SHA-1 已变化"));
        }
        Ok(())
    }
}

async fn stage(
    s: &AppState,
    a: &Session,
    d: &dyn Destination,
    file: &File,
    input: &mut Input,
) -> Result<StagedUpload, Error> {
    let parent = split_path(&file.path).0;
    d.ensure_dir(&parent).await.map_err(|e| failed(s, e))?;
    let temp = join_path(&parent, &format!(".qm-upload-{}", random_token(16)));
    let (reader, writer) = tokio::io::duplex(256 * 1024);
    let request = UploadRequest {
        dst_path: &temp,
        reader: Box::new(reader),
        expected_len: Some(file.size),
        expect_existing: false,
        progress: Default::default(),
        cancel: Default::default(),
        immediate: false,
    };
    let (sent, staged) = tokio::join!(input.feed(a, file, writer), d.stage_upload(request));
    let staged = staged.map_err(|e| failed(s, e))?;
    if let Err(err) = sent {
        if let Err(e) = d.delete(&staged.temp_path).await
            && e.abort_run()
        {
            return Err(failed(s, e));
        }
        return Err(err);
    }
    Ok(staged)
}

async fn verified(
    s: &AppState,
    d: &dyn Destination,
    path: &str,
    file: &File,
) -> Result<bool, Error> {
    // CD2 改名后可能短暂看不到文件，只按路径回查，不刷新目录。
    for delay in [0, 300, 700, 1500, 3000, 5000] {
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if d.stat(path)
            .await
            .map_err(|e| failed(s, e))?
            .is_some_and(|e| e.name == split_path(path).1 && same(&e, file.size, &file.sha1))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn publish(
    s: &AppState,
    a: &Session,
    d: &Cd2Destination,
    staged: &StagedUpload,
    file: &File,
) -> Result<Option<String>, Error> {
    if !verified(s, d, &staged.temp_path, file).await? {
        return Err(conflict("云端临时文件未通过校验"));
    }
    let current = d.stat(&file.path).await.map_err(|e| failed(s, e))?;
    recheck(s, a)?;
    let old = match (&file.previous, current) {
        (None, None) => None,
        (Some(prev), Some(now))
            if a.overwrite
                && now.name == prev.name
                && now.write_time == prev.write_time
                && prev.size >= 0
                && same(&now, prev.size as u64, prev.sha1.as_deref().unwrap_or("")) =>
        {
            // 备份索引仍由原任务维护，独立上传无权替换任务管理的文件。
            if s.store.list_jobs()?.iter().any(|j| {
                j.destination_id == a.destination && path_within_root(&file.path, &j.remote_dir)
            }) {
                return Err(conflict("不能替换备份任务中的文件"));
            }
            let retained = format!("{}.previous-{}", file.path, random_token(8));
            d.rename_manual(&file.path, &retained)
                .await
                .map_err(|e| failed(s, e))?;
            Some(retained)
        }
        _ => return Err(conflict("上传期间目标已变化，停止发布")),
    };
    // 即使改名调用返回失败也可能已经生效，先按正式名核对，绝不删旧重试。
    if let Err(e) = d.rename_manual(&staged.temp_path, &file.path).await
        && e.abort_run()
    {
        return Err(failed(s, e));
    }
    if !verified(s, d, &file.path, file).await? {
        if let Some(ref retained) = old
            && d.stat(&file.path)
                .await
                .map_err(|e| failed(s, e))?
                .is_none()
        {
            d.rename_manual(retained, &file.path)
                .await
                .map_err(|e| failed(s, e))?;
        }
        return Err(conflict("正式文件未通过校验，请核对云端目录"));
    }
    Ok(old)
}

async fn transfer(
    s: &AppState,
    a: &Session,
    d: &Cd2Destination,
    batch: &Batch,
    body: Body,
) -> Result<Vec<Value>, Error> {
    let mut input = Input {
        body,
        rest: bytes::Bytes::new(),
    };
    let mut receipts = vec![];
    let policy = s.store.policy();
    for group in batch
        .files
        .chunks(policy.upload_batch.clamp(1, 32) as usize)
    {
        let mut staged = vec![];
        let result = async {
            for file in group {
                recheck(s, a)?;
                staged.push(stage(s, a, d, file, &mut input).await?);
            }
            a.progress.lock().unwrap().state = "verifying";
            d.wait_manual(&staged).await.map_err(|e| failed(s, e))?;
            for (file, temp) in group.iter().zip(&staged) {
                let previous = publish(s, a, d, temp, file).await?;
                receipts.push(
                    json!({"path":file.path,"sha1":file.sha1,"size":file.size,"previous":previous}),
                );
                let mut p = a.progress.lock().unwrap();
                p.uploaded += 1;
                p.sent += file.size;
            }
            a.progress.lock().unwrap().state = "receiving";
            Ok::<(), Error>(())
        }
        .await;
        if let Err(err) = result {
            if err.0 != StatusCode::TOO_MANY_REQUESTS {
                for temp in staged {
                    if let Err(e) = d.delete(&temp.temp_path).await
                        && e.abort_run()
                    {
                        return Err(failed(s, e));
                    }
                }
            }
            return Err(err);
        }
    }
    Ok(receipts)
}

pub(super) async fn data(
    State(s): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    let a = session(&s, peer, &headers)?.ok_or_else(denied)?;
    let _guard = s.runner.try_upload().ok_or_else(busy)?;
    let _step = a.begin("ready", "receiving")?;
    let batch = {
        let mut p = a.progress.lock().unwrap();
        let batch = p.batch.take().ok_or_else(denied)?;
        if headers.get("x-qm-batch").and_then(|v| v.to_str().ok()) != Some(batch.id.as_str())
            || headers
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                != Some(p.batch_size)
        {
            return Err(conflict("批次或长度不符"));
        }
        batch
    };
    let dest = destination(&s, &a)?;
    tokio::time::sleep(Duration::from_millis(s.store.policy().rpc_gap_ms)).await;
    let receipts = transfer(&s, &a, &dest, &batch, body).await?;
    let mut p = a.progress.lock().unwrap();
    p.updated = Instant::now();
    p.state = if batch.last { "complete" } else { "waiting" };
    Ok(Json(
        json!({"state":p.state,"receipts":receipts,"verified":true}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{jobs::fake::FakeDest, web::api::tests::test_state};

    fn session_for_test() -> Session {
        Session {
            key_id: 1,
            destination: 1,
            config: String::new(),
            root: "/盘".into(),
            path: "/盘/影视".into(),
            folder: true,
            overwrite: false,
            bytes: AtomicU64::new(0),
            progress: Mutex::new(Progress {
                state: "waiting",
                updated: Instant::now(),
                batch: None,
                batch_size: 0,
                sent: 0,
                uploaded: 0,
                skipped: 0,
                dirs: 0,
            }),
        }
    }
    fn item(name: &str, bytes: &[u8]) -> Item {
        Item {
            relative: name.into(),
            size: bytes.len() as u64,
            sha1: hex::encode(Sha1::digest(bytes)),
            dir: false,
        }
    }

    #[test]
    fn 上传只接受授权范围内的相对路径() {
        let mut a = session_for_test();
        for bad in [
            "/绝对",
            "../目录",
            "a//b",
            "a/./b",
            "a\\b",
            "a/../b",
            "a.bmpart",
            "a.BMPART/子项",
            "",
        ] {
            assert!(target(&a, &item(bad, b"")).is_err(), "{bad}");
        }
        assert_eq!(
            target(&a, &item("剧/一.mp4", b"")).ok().unwrap(),
            "/盘/影视/剧/一.mp4"
        );
        a.path = "/盘".into();
        assert!(target(&a, &item("quantumark/config/x", b"")).is_err());
        a.folder = false;
        assert!(target(&a, &item("extra", b"")).is_err());
    }

    #[test]
    fn 跳过必须同时匹配摘要和大小() {
        let mut e = RemoteEntry {
            name: "剧".into(),
            is_dir: false,
            size: 5,
            sha1: None,
            write_time: None,
        };
        assert!(!same(&e, 5, &"a".repeat(40)));
        e.sha1 = Some("A".repeat(40));
        assert!(same(&e, 5, &"a".repeat(40)));
        assert!(!same(&e, 4, &"a".repeat(40)));
        assert!(!same(&e, 5, &"b".repeat(40)));
        e.is_dir = true;
        assert!(!same(&e, 5, &"a".repeat(40)));
    }

    #[tokio::test]
    async fn 分批切流含空文件_摘要错误只清理本次临时文件() {
        let (_dir, s, _) = test_state();
        let a = session_for_test();
        let d = FakeDest::new();
        let mut input = Input {
            body: Body::from("abcdefghi"),
            rest: bytes::Bytes::new(),
        };
        for (i, expected) in ["abc", "", "def", "bad"].iter().enumerate() {
            let file = File {
                path: format!("/盘/影视/{i}"),
                size: expected.len() as u64,
                sha1: item("", expected.as_bytes()).sha1,
                previous: None,
            };
            d.put(&file.path, b"old");
            let result = stage(&s, &a, &d, &file, &mut input).await;
            if i == 3 {
                assert!(result.is_err());
            } else {
                let tmp = result.ok().unwrap();
                assert_eq!(d.content(&tmp.temp_path).unwrap(), expected.as_bytes());
            }
            assert_eq!(d.content(&file.path).unwrap(), b"old");
        }
        assert_eq!(d.list_count(), 0);
        assert_eq!(d.delete_count(), 1);
        assert_eq!(a.bytes.load(Ordering::Relaxed), 9);
    }

    #[tokio::test]
    async fn 冲突另存不删除且限流立即冷却() {
        let (_dir, s, _) = test_state();
        let d = FakeDest::new();
        let path = "/盘/影视/x.mp4";
        let f = item("x.mp4", b"abc");
        d.put(path, b"xyz");
        let (alt, send, old) = choose(&s, &d, path, &f, false).await.ok().unwrap();
        assert!(send && old.is_none());
        assert_eq!(alt, "/盘/影视/x (a9993e364706).mp4");
        d.put(&alt, b"123");
        assert!(choose(&s, &d, path, &f, false).await.is_err());
        assert!(choose(&s, &d, path, &f, true).await.is_err());
        *d.risk_stat_on.lock().unwrap() = Some("x.mp4".into());
        assert_eq!(
            choose(&s, &d, path, &f, false).await.unwrap_err().0,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert!(get_cooldown(&s.store).unwrap() > now());
        assert_eq!(d.list_count(), 0);
        assert_eq!(d.delete_count(), 0);
    }
}
