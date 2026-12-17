// 测试用的假目的地：在内存里模拟一个云盘。
//
// 只用来验证任务逻辑（增量判断、首次认领、同步删除、失败中止、保留份数），
// 不涉及任何网络。真实的 CD2 接口由「测试连接 / 自检」在实机上验证。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::destination::{
    DestError, Destination, PermissionSummary, ProbeReport, RemoteEntry, StagedUpload,
    UploadOutcome, UploadRequest, split_path,
};

#[derive(Default)]
pub struct FakeDest {
    files: Mutex<HashMap<String, Vec<u8>>>,
    dirs: Mutex<HashSet<String>>,
    /// 接下来多少次上传要失败
    pub fail_uploads: Mutex<usize>,
    /// 命中这个路径时返回风控错误
    pub risk_on: Mutex<Option<String>>,
    /// 命中这些子串的上传一律失败（按文件点名，比计数器更精确）
    pub fail_paths: Mutex<HashSet<String>>,
    /// 接下来多少次删除要失败
    pub fail_deletes: Mutex<usize>,
    /// 接下来多少次下载要失败
    pub fail_downloads: Mutex<usize>,
    pub uploads: Mutex<Vec<String>>,
    pub deletes: Mutex<Vec<String>>,
    pub downloads: Mutex<Vec<String>>,
    pub list_calls: AtomicU64,
    /// stat / ensure_dir / read_small 调用次数（测试断言用）
    pub stat_calls: AtomicU64,
    pub ensure_dir_calls: AtomicU64,
    pub read_calls: AtomicU64,
    /// 路径含该子串时 stat 返回风控错误
    pub risk_stat_on: Mutex<Option<String>>,
    /// 模拟 CD2 行为：父目录不存在时 stage_upload 返回 NotFound（需先 ensure_dir）
    pub require_parent_dir: std::sync::atomic::AtomicBool,
}

impl FakeDest {
    pub fn new() -> FakeDest {
        let mut dirs = HashSet::new();
        dirs.insert("/".to_string());
        FakeDest {
            files: Mutex::new(HashMap::new()),
            dirs: Mutex::new(dirs),
            ..Default::default()
        }
    }

    /// 预置一个远端文件（模拟 115 上已有的内容）。
    pub fn put(&self, path: &str, content: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_string(), content.to_vec());
        let (parent, _) = split_path(path);
        self.ensure_parents(&parent);
    }

    fn ensure_parents(&self, path: &str) {
        let mut dirs = self.dirs.lock().unwrap();
        dirs.insert("/".to_string());
        let mut cur = path.trim_end_matches('/').to_string();
        while !cur.is_empty() && cur != "/" {
            dirs.insert(cur.clone());
            cur = split_path(&cur).0;
        }
    }

    pub fn exists(&self, path: &str) -> bool {
        self.files.lock().unwrap().contains_key(path) || self.dirs.lock().unwrap().contains(path)
    }

    pub fn content(&self, path: &str) -> Option<Vec<u8>> {
        self.files.lock().unwrap().get(path).cloned()
    }

    pub fn upload_count(&self) -> usize {
        self.uploads.lock().unwrap().len()
    }

    pub fn delete_count(&self) -> usize {
        self.deletes.lock().unwrap().len()
    }

    pub fn list_count(&self) -> u64 {
        self.list_calls.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl Destination for FakeDest {
    async fn probe(&self) -> Result<ProbeReport, DestError> {
        Ok(ProbeReport {
            product: "FakeCloudDrive".to_string(),
            version: "test".to_string(),
            cloud_api_version: "test".to_string(),
            root_exists: true,
            root_path: "/115open".to_string(),
            permissions: Some(PermissionSummary {
                list: true,
                read: true,
                create_folder: true,
                create_file: true,
                write: true,
                rename: true,
                delete: true,
                transfer_tasks: true,
            }),
            token_root: None,
            space: None,
            missing: Vec::new(),
            token_info_error: None,
        })
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>, DestError> {
        self.list_calls.fetch_add(1, Ordering::Relaxed);
        let path = path.trim_end_matches('/');
        let mut out = Vec::new();
        for (p, content) in self.files.lock().unwrap().iter() {
            if split_path(p).0 == path {
                out.push(RemoteEntry {
                    name: split_path(p).1,
                    is_dir: false,
                    size: content.len() as i64,
                    sha1: None,
                    write_time: None,
                });
            }
        }
        for d in self.dirs.lock().unwrap().iter() {
            if d != "/" && split_path(d).0 == path {
                out.push(RemoteEntry {
                    name: split_path(d).1,
                    is_dir: true,
                    size: 0,
                    sha1: None,
                    write_time: None,
                });
            }
        }
        Ok(out)
    }

    async fn stat(&self, path: &str) -> Result<Option<RemoteEntry>, DestError> {
        self.stat_calls.fetch_add(1, Ordering::Relaxed);
        if let Some(pat) = self.risk_stat_on.lock().unwrap().clone() {
            if path.contains(&pat) {
                return Err(DestError::RiskControl("770004".to_string()));
            }
        }
        if let Some(content) = self.files.lock().unwrap().get(path) {
            return Ok(Some(RemoteEntry {
                name: split_path(path).1,
                is_dir: false,
                size: content.len() as i64,
                sha1: None,
                write_time: None,
            }));
        }
        if self.dirs.lock().unwrap().contains(path) {
            return Ok(Some(RemoteEntry {
                name: split_path(path).1,
                is_dir: true,
                size: 0,
                sha1: None,
                write_time: None,
            }));
        }
        Ok(None)
    }

    async fn ensure_dir(&self, path: &str) -> Result<(), DestError> {
        self.ensure_dir_calls.fetch_add(1, Ordering::Relaxed);
        self.ensure_parents(path.trim_end_matches('/'));
        Ok(())
    }

    async fn upload(&self, req: UploadRequest<'_>) -> Result<UploadOutcome, DestError> {
        let staged = self.stage_upload(req).await?;
        let mut out = self
            .commit_uploads(vec![staged], &Arc::new(AtomicBool::new(false)))
            .await?;
        out.pop()
            .unwrap_or_else(|| Err(DestError::Other("没有结果".to_string())))
    }

    async fn stage_upload(&self, mut req: UploadRequest<'_>) -> Result<StagedUpload, DestError> {
        if let Some(pattern) = self.risk_on.lock().unwrap().clone() {
            if req.dst_path.contains(&pattern) {
                return Err(DestError::RiskControl("770004".to_string()));
            }
        }
        {
            let mut fail = self.fail_uploads.lock().unwrap();
            if *fail > 0 {
                *fail -= 1;
                return Err(DestError::Transient("模拟上传失败".to_string()));
            }
        }
        if self
            .fail_paths
            .lock()
            .unwrap()
            .iter()
            .any(|p| req.dst_path.contains(p.as_str()))
        {
            return Err(DestError::Transient("模拟按路径失败".to_string()));
        }
        let mut content = Vec::new();
        req.reader
            .read_to_end(&mut content)
            .await
            .map_err(|e| DestError::Other(e.to_string()))?;
        if let Some(expected) = req.expected_len {
            if expected != content.len() as u64 {
                return Err(DestError::Other("长度不一致".to_string()));
            }
        }
        let (dir, name) = split_path(req.dst_path);
        if self.require_parent_dir.load(Ordering::Relaxed)
            && !self.dirs.lock().unwrap().contains(&dir)
        {
            return Err(DestError::NotFound(format!("父目录不存在: {dir}")));
        }
        self.ensure_parents(&dir);
        // 阶段一只写临时名，正式名留到结算时才出现（和 CD2 的行为一致）
        let temp_path = crate::destination::join_path(&dir, &format!("{name}.bmpart"));
        self.files
            .lock()
            .unwrap()
            .insert(temp_path.clone(), content.clone());
        Ok(StagedUpload {
            dst_path: req.dst_path.to_string(),
            temp_path,
            size: content.len() as u64,
            expect_existing: req.expect_existing,
        })
    }

    async fn commit_uploads(
        &self,
        staged: Vec<StagedUpload>,
        _cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Result<UploadOutcome, DestError>>, DestError> {
        let mut out = Vec::with_capacity(staged.len());
        for s in staged {
            // 模拟「CD2 传到 115」这一步失败
            if let Some(pattern) = self.risk_on.lock().unwrap().clone() {
                if s.dst_path.contains(&pattern) {
                    return Err(DestError::RiskControl("770004".to_string()));
                }
            }
            let content = match self.files.lock().unwrap().remove(&s.temp_path) {
                Some(c) => c,
                None => {
                    out.push(Err(DestError::Transient("临时文件不见了".to_string())));
                    continue;
                }
            };
            {
                let mut fail = self.fail_uploads.lock().unwrap();
                if *fail > 0 {
                    *fail -= 1;
                    out.push(Err(DestError::Transient("模拟上传失败".to_string())));
                    continue;
                }
            }
            // 改名：目标已存在且不要求覆盖时模拟成一个独立的失败
            let exists = self.files.lock().unwrap().contains_key(&s.dst_path);
            if exists && !s.expect_existing {
                out.push(Err(DestError::Transient("目标已存在".to_string())));
                continue;
            }
            self.files
                .lock()
                .unwrap()
                .insert(s.dst_path.clone(), content.clone());
            self.uploads.lock().unwrap().push(s.dst_path.clone());
            out.push(Ok(UploadOutcome {
                size: content.len() as i64,
            }));
        }
        Ok(out)
    }

    async fn delete(&self, path: &str) -> Result<(), DestError> {
        {
            let mut fail = self.fail_deletes.lock().unwrap();
            if *fail > 0 {
                *fail -= 1;
                return Err(DestError::Transient("模拟删除失败".to_string()));
            }
        }
        let mut files = self.files.lock().unwrap();
        if files.remove(path).is_some() {
            drop(files);
            self.deletes.lock().unwrap().push(path.to_string());
            return Ok(());
        }
        drop(files);
        let mut dirs = self.dirs.lock().unwrap();
        if dirs.remove(path) {
            drop(dirs);
            self.deletes.lock().unwrap().push(path.to_string());
            return Ok(());
        }
        Err(DestError::NotFound(path.to_string()))
    }

    async fn read_small(&self, path: &str, max_bytes: usize) -> Result<Vec<u8>, DestError> {
        self.read_calls.fetch_add(1, Ordering::Relaxed);
        match self.content(path) {
            Some(c) if c.len() <= max_bytes => Ok(c),
            Some(_) => Err(DestError::Other("超过读取上限".to_string())),
            None => Err(DestError::NotFound(path.to_string())),
        }
    }

    async fn download(
        &self,
        path: &str,
        mut writer: Box<dyn AsyncWrite + Send + Unpin>,
        progress: Arc<AtomicU64>,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64, DestError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(DestError::Other("下载已取消".to_string()));
        }
        if let Some(pattern) = self.risk_on.lock().unwrap().clone() {
            if path.contains(&pattern) {
                return Err(DestError::RiskControl("770004".to_string()));
            }
        }
        {
            let mut fail = self.fail_downloads.lock().unwrap();
            if *fail > 0 {
                *fail -= 1;
                return Err(DestError::Transient("模拟下载失败".to_string()));
            }
        }
        let data = self
            .content(path)
            .ok_or_else(|| DestError::NotFound(path.to_string()))?;
        writer
            .write_all(&data)
            .await
            .map_err(|e| DestError::Other(e.to_string()))?;
        writer
            .flush()
            .await
            .map_err(|e| DestError::Other(e.to_string()))?;
        writer
            .shutdown()
            .await
            .map_err(|e| DestError::Other(e.to_string()))?;
        let n = data.len() as u64;
        progress.store(n, Ordering::Relaxed);
        self.downloads.lock().unwrap().push(path.to_string());
        Ok(n)
    }
}

/// 测试用的运行上下文：日志写到临时文件。
pub fn test_ctx(policy: crate::model::Policy) -> (crate::jobs::RunCtx, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.log");
    let file = std::fs::File::create(&path).unwrap();
    // 每轮给一个不同的 run id：失败隔离靠它去重「同一轮只计一次」，
    // 固定成 1 会让同一测试里的第二轮被误当成重复。
    static NEXT_RUN: AtomicU64 = AtomicU64::new(1);
    let run_id = NEXT_RUN.fetch_add(1, Ordering::Relaxed) as i64;
    let ctx = crate::jobs::RunCtx::new(
        run_id,
        "测试任务",
        policy,
        Arc::new(AtomicBool::new(false)),
        file,
    );
    (ctx, dir)
}

/// 快速失败策略：连续失败 2 次就停，间隔都取 0，测试跑得快。
pub fn fast_policy() -> crate::model::Policy {
    let mut p = crate::model::Policy::default();
    p.file_gap_ms = 0;
    p.list_gap_ms = 0;
    p.delete_gap_ms = 0;
    p.rpc_gap_ms = 0;
    p.max_failures = 2;
    p
}
