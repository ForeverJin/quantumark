// CD2 目的地实现：把通用的 Destination 操作翻译成 CD2 的 gRPC 调用。
//
// 上传流程（关键设计）：
//   1. 先在云端建 <名字>.bmpart 临时文件并写入数据，由 CD2 负责上传到 115；
//   2. 等 CD2 的上传任务到终态，核对大小；
//   3. 校验通过后才改成正式名（旧版本在此之前一直保留）。
//   这样既不依赖 CD2 对同名文件的处理策略，也不会出现「新版没传完、旧版已删除」。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use http_body_util::{BodyExt, Empty};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use super::client::{Cd2Client, Cd2Error, UploadState, is_risk_control, to_remote_entry};
use crate::destination::{
    DestError, Destination, PermissionSummary, ProbeReport, RemoteEntry, SpaceView, StagedUpload,
    UploadOutcome, UploadRequest, join_path, split_path,
};
use crate::model::{DestSecret, Policy};
use crate::pb;

/// 阿里/Debian 上的进度判定的下限速度：按 128 KiB/s 估算等待上传完成的总时长。
const MIN_SPEED_BYTES_PER_SEC: u64 = 128 * 1024;
/// 流式下载时单个数据块等待上限，防止对端僵死无限挂起。
const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(180);
/// 批量改名失败后、逐个覆盖同名文件之前，留给 115 的目录列表赶上刚才上传的时间。
const TEMP_SETTLE_WAIT: Duration = Duration::from_secs(3);

type HttpClient = Client<HttpConnector, Empty<bytes::Bytes>>;

pub struct Cd2Destination {
    client: Cd2Client,
    http: HttpClient,
    root: String,
    policy: Policy,
    /// API Token 原文（用于查令牌权限），Password 模式为 None
    token: Option<String>,
}

impl Cd2Destination {
    pub fn new(
        address: &str,
        secret: DestSecret,
        root: &str,
        policy: &Policy,
    ) -> Result<Cd2Destination, DestError> {
        let root = root.trim_end_matches('/').to_string();
        if root.is_empty() || !root.starts_with('/') {
            return Err(DestError::Other(format!(
                "根路径要以 / 开头，例如 /115open（当前: {root}）"
            )));
        }
        let token = match &secret {
            DestSecret::Token { token } => Some(token.clone()),
            DestSecret::Password { .. } => None,
        };
        let client = Cd2Client::new(address, secret, policy).map_err(|e| e.into_dest())?;
        let http = Client::builder(TokioExecutor::new()).build_http::<Empty<bytes::Bytes>>();
        Ok(Cd2Destination {
            client,
            http,
            root,
            policy: policy.clone(),
            token,
        })
    }

    /// 等一批临时文件名下的任务到终态，返回与入参同序的结果。
    ///
    /// 关键是**先到的先返回**：调用方按完成顺序立刻改名，原名位就腾出来给
    /// 新文件。实测 CD2 对 64 个并发文件是匀速填充的（19 秒摊平），如果等
    /// 「整批里最慢的那个」才结算，就会被最慢的拖住，白白空转。
    ///
    /// - 「还没传完」不返回；到 `deadline` 仍没到终态的按超时错误返回。
    /// - 风控错误整批直接返回。
    async fn wait_staged(
        &self,
        staged: &[StagedUpload],
        cancel: &std::sync::atomic::AtomicBool,
        deadline: Instant,
    ) -> Result<Vec<(usize, Result<(UploadState, Option<u64>), DestError>)>, DestError> {
        use std::collections::HashMap;

        let poll_max = Duration::from_millis(self.policy.poll_ms.max(1000));
        let mut interval = Duration::from_millis(300);
        let started = Instant::now();
        let find_grace = Duration::from_secs(1);
        let mut settled: Vec<Option<Result<(UploadState, Option<u64>), DestError>>> =
            vec![None; staged.len()];
        let mut notes: HashMap<usize, String> = HashMap::new();
        let mut done: Vec<(usize, Result<(UploadState, Option<u64>), DestError>)> = Vec::new();

        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(DestError::Other("已取消".to_string()));
            }

            let pending: Vec<usize> = (0..staged.len())
                .filter(|i| settled[*i].is_none())
                .collect();
            if pending.is_empty() {
                break;
            }
            let paths: Vec<String> = pending
                .iter()
                .map(|i| staged[*i].temp_path.clone())
                .collect();
            let tasks = match self.client.upload_tasks_batch(&paths).await {
                Ok(t) => t,
                Err(Cd2Error::PermissionDenied(m)) => {
                    return Err(DestError::Permission(format!(
                        "令牌缺少「查看传输任务」权限，无法确认 CD2 是否已把文件传到 115。\
                         到 CD2 网页 → 令牌管理 → 编辑该令牌 → 勾选「查看传输任务」后重试。（{m}）"
                    )));
                }
                Err(e) => return Err(e.into_dest()),
            };

            for &i in &pending {
                let s = &staged[i];
                let mut mine: Vec<&pb::UploadFileInfo> = tasks
                    .iter()
                    .filter(|t| t.dest_path == s.temp_path)
                    .collect();
                mine.sort_by_key(|t| std::cmp::Reverse(t.transfered_bytes));

                let mut terminal = None;
                let mut last_error = String::new();
                let mut all_bad = !mine.is_empty();
                for task in &mine {
                    match Cd2Client::task_state(task) {
                        UploadState::Failed => {
                            last_error = task.error_message.clone();
                            if is_risk_control(&last_error) {
                                return Err(DestError::RiskControl(last_error));
                            }
                        }
                        UploadState::Stopped => {
                            last_error = if task.error_message.is_empty() {
                                "上传任务被取消或暂停".to_string()
                            } else {
                                task.error_message.clone()
                            };
                        }
                        state @ (UploadState::Finished | UploadState::Skipped) => {
                            terminal = Some((state, Some(task.size)));
                        }
                        UploadState::Running => all_bad = false,
                    }
                }

                let outcome = if let Some(t) = terminal {
                    Some(Ok(t))
                } else if !last_error.is_empty() && all_bad {
                    Some(Err(DestError::Transient(format!(
                        "CD2 上传失败: {last_error}"
                    ))))
                } else if mine.is_empty() && started.elapsed() >= find_grace {
                    // 已完成的任务会从 CD2 列表里消失，所以查不到时用定点查询确认。
                    // 这里必须查：否则这些文件会被误判成「还没传完」而一直等到超时。
                    match self.client.find(&s.temp_path).await {
                        Ok(Some(e)) if e.size.max(0) as u64 == s.size => {
                            Some(Ok((UploadState::Finished, Some(e.size.max(0) as u64))))
                        }
                        Ok(Some(_)) => None, // 大小还对不上，继续等
                        Ok(None) => Some(Err(DestError::Transient(format!(
                            "上传完成后找不到临时文件: {}",
                            s.temp_path
                        )))),
                        Err(e) => return Err(e.into_dest()),
                    }
                } else {
                    None
                };

                if let Some(o) = outcome {
                    settled[i] = Some(o.clone());
                    done.push((i, o));
                    continue;
                }

                let note = match mine.first() {
                    Some(t) => {
                        let pct = if t.size > 0 {
                            t.transfered_bytes.saturating_mul(100) / t.size
                        } else {
                            0
                        };
                        format!("{}({}%)", t.status, pct)
                    }
                    None => "等待 CD2 建立上传任务".to_string(),
                };
                if notes.get(&i) != Some(&note) {
                    tracing::debug!(path = s.temp_path, state = %note, "CD2 上传状态");
                    notes.insert(i, note);
                }
            }

            if settled.iter().all(|s| s.is_some()) {
                break;
            }
            if Instant::now() > deadline {
                for (i, slot) in settled.iter_mut().enumerate() {
                    if slot.is_none() {
                        let e = Err(DestError::Transient(format!(
                            "等待 CD2 上传完成超时（已发送 {} 字节）",
                            staged[i].size
                        )));
                        *slot = Some(e.clone());
                        done.push((i, e));
                    }
                }
                break;
            }
            tokio::time::sleep(interval).await;
            interval = (interval * 2).min(poll_max);
        }

        Ok(done)
    }

    /// 手动上传只等待本批写完。正式发布由调用方逐项核对摘要，绝不走备份的删旧回退。
    pub async fn wait_manual(&self, staged: &[StagedUpload]) -> Result<(), DestError> {
        let mut pending = staged.to_vec();
        let largest = staged.iter().map(|s| s.size).max().unwrap_or(0);
        let deadline = Instant::now()
            + Duration::from_secs((600 + largest / MIN_SPEED_BYTES_PER_SEC).min(24 * 3600));
        let cancel = AtomicBool::new(false);
        while !pending.is_empty() {
            let mut done = self.wait_staged(&pending, &cancel, deadline).await?;
            if done.is_empty() {
                return Err(DestError::Transient("等待上传完成超时".into()));
            }
            done.sort_by_key(|(index, _)| std::cmp::Reverse(*index));
            for (index, result) in done {
                result?;
                pending.swap_remove(index);
            }
        }
        Ok(())
    }

    /// 仅允许同目录改名，不删除同名目标，也不自动重试。
    pub async fn rename_manual(&self, from: &str, to: &str) -> Result<(), DestError> {
        let (parent, name) = split_path(to);
        if parent != split_path(from).0 || name.is_empty() {
            return Err(DestError::Other("手动上传只能在同目录内改名".into()));
        }
        self.client.rename(from, &name).await.map_err(|e| e.into_dest())
    }

    /// 结算一批：等传完 → 校验大小 → 批量改名（必要时先批量删旧版本）。
    async fn commit_batch(
        &self,
        staged: Vec<StagedUpload>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<Result<UploadOutcome, DestError>>, DestError> {
        if staged.is_empty() {
            return Ok(Vec::new());
        }
        let deadline = Instant::now()
            + (Duration::from_secs(600)
                + Duration::from_secs(
                    staged.iter().map(|s| s.size).max().unwrap_or(0) / MIN_SPEED_BYTES_PER_SEC,
                ))
            .min(Duration::from_secs(24 * 3600));

        let mut results: Vec<Option<Result<UploadOutcome, DestError>>> = vec![None; staged.len()];

        // 谁先传完谁先发布：腾出来的位子立刻给新文件，而不是等整批最慢的那个。
        loop {
            let waiting: Vec<usize> = (0..staged.len())
                .filter(|i| results[*i].is_none())
                .collect();
            if waiting.is_empty() {
                break;
            }
            let batch: Vec<StagedUpload> = waiting.iter().map(|i| staged[*i].clone()).collect();
            let done = self.wait_staged(&batch, cancel, deadline).await?;
            if done.is_empty() {
                break;
            }

            // 校验大小，通过的收集起来一起批量发布
            let mut ready: Vec<usize> = Vec::new();
            let mut failed: Vec<(usize, DestError)> = Vec::new();
            for (idx, outcome) in done {
                let slot = waiting[idx];
                let s = &staged[slot];
                match outcome {
                    Ok((state, remote_size)) => {
                        let sent = s.size;
                        let size_unknown = remote_size.map(|v| v == 0 && sent > 0).unwrap_or(true);
                        let verified = if size_unknown || matches!(state, UploadState::Skipped) {
                            match self.client.find(&s.temp_path).await {
                                Ok(Some(e)) if e.size.max(0) as u64 == sent => Ok(()),
                                Ok(Some(e)) => Err(DestError::Transient(format!(
                                    "大小校验不通过：本地 {sent}，远端 {}",
                                    e.size
                                ))),
                                Ok(None) => Err(DestError::Transient(format!(
                                    "上传完成后找不到临时文件: {}",
                                    s.temp_path
                                ))),
                                Err(e) => Err(e.into_dest()),
                            }
                        } else if let Some(size) = remote_size {
                            if size != sent {
                                Err(DestError::Transient(format!(
                                    "大小校验不通过：本地 {sent}，上传任务回报 {size}"
                                )))
                            } else {
                                Ok(())
                            }
                        } else {
                            Ok(())
                        };
                        match verified {
                            Ok(()) => ready.push(slot),
                            Err(e) => failed.push((slot, e)),
                        }
                    }
                    Err(e) => failed.push((slot, e)),
                }
            }
            for (slot, e) in failed {
                results[slot] = Some(Err(e));
            }
            if !ready.is_empty() {
                let items: Vec<StagedUpload> = ready.iter().map(|i| staged[*i].clone()).collect();
                let renamed = self.publish_batch(&items, cancel).await?;
                for (slot, res) in ready.into_iter().zip(renamed) {
                    results[slot] = Some(res);
                }
            }
        }

        // 没成功的临时文件要清掉（风控命中时不再发请求）
        let leftovers: Vec<String> = results
            .iter()
            .enumerate()
            .filter(|(_, r)| r.as_ref().is_none_or(|v| v.is_err()))
            .map(|(i, _)| staged[i].temp_path.clone())
            .collect();
        if !leftovers.is_empty() {
            let _ = self.client.delete_many(&leftovers).await;
        }

        Ok(results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(DestError::Other("未完成".to_string()))))
            .collect())
    }

    /// 批量发布：先批量删旧版本（需要时），再批量改名；批量改名失败就逐个退回。
    async fn publish_batch(
        &self,
        staged: &[StagedUpload],
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<Result<UploadOutcome, DestError>>, DestError> {
        let mut results: Vec<Result<UploadOutcome, DestError>> =
            vec![Err(DestError::Other("未发布".to_string())); staged.len()];

        // 1. 旧版本：批量删一次，失败的再逐个处理
        let olds: Vec<String> = staged
            .iter()
            .filter(|s| s.expect_existing)
            .map(|s| s.dst_path.clone())
            .collect();
        if !olds.is_empty() {
            if let Err(e) = self.client.delete_many(&olds).await {
                if let Cd2Error::RiskControl(m) = e {
                    return Err(DestError::RiskControl(m));
                }
                for p in &olds {
                    match self.client.delete(p).await {
                        Ok(()) | Err(Cd2Error::NotFound(_)) => {}
                        Err(e) => return Err(e.into_dest()),
                    }
                }
            }
        }

        // 2. 批量改名
        //
        // 实测语义：一批里只要有一项失败（比如目标已存在），整个 RPC 返回错误，
        // **但已经处理过的项仍然生效**。所以失败后不能盲目逐个重试，否则会把
        // 已改好的临时名再改一次（源路径已不存在）。这里先回查真实状态。
        let items: Vec<(String, String)> = staged
            .iter()
            .map(|s| (s.temp_path.clone(), split_path(&s.dst_path).1))
            .collect();
        match self.client.rename_many(&items).await {
            Ok(()) => {
                return Ok(staged
                    .iter()
                    .map(|s| {
                        Ok(UploadOutcome {
                            size: s.size as i64,
                        })
                    })
                    .collect());
            }
            Err(Cd2Error::RiskControl(m)) => return Err(DestError::RiskControl(m)),
            Err(e) => {
                tracing::debug!(error = %e, count = staged.len(), "批量改名失败，回查实际状态");
            }
        }

        // 3. 逐项回查：正式名已存在且大小对得上就算成功（批量改名已经处理过的部分；或者
        //    云端早就有同大小的文件、改名被拒——按大小认领）。其余的记下来，等目录稳定后再单独改名。
        let mut pending: Vec<usize> = Vec::new();
        for (i, s) in staged.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                results[i] = Err(DestError::Other("已取消".to_string()));
                continue;
            }
            let already = self.client.find(&s.dst_path).await;
            tracing::debug!(
                dst = %s.dst_path,
                temp = %s.temp_path,
                local = s.size,
                remote = already.as_ref().ok().and_then(|e| e.as_ref().map(|e| e.size)),
                "批量改名失败后回查正式名"
            );
            match already {
                Ok(Some(entry)) if entry.size.max(0) as u64 == s.size => {
                    // 认领之后临时文件就是多余的，不能留在云端
                    let _ = self.client.delete(&s.temp_path).await;
                    results[i] = Ok(UploadOutcome {
                        size: s.size as i64,
                    });
                }
                Err(e) => results[i] = Err(e.into_dest()),
                _ => pending.push(i),
            }
        }
        if !pending.is_empty() {
            self.settle_dirs(staged, &pending).await?;
            for i in pending {
                if cancel.load(Ordering::Relaxed) {
                    results[i] = Err(DestError::Other("已取消".to_string()));
                    continue;
                }
                results[i] = self
                    .publish_one(&staged[i].temp_path, &staged[i].dst_path, staged[i].size)
                    .await;
            }
        }
        Ok(results)
    }

    /// 批量改名没成、要逐个覆盖之前：先等 115 的目录列表赶上刚才的上传，再强制刷新这些文件
    /// 所在的目录。
    ///
    /// 刚上传的文件要过几秒才会出现在 115 的目录列表里，在那之前 CD2 按路径找它可能失败
    /// （文件本身一直在云端）。删旧文件、改名都靠这个查找，不先等出来就会出现
    /// 「旧版本删了、新版本还卡在临时名上」。
    async fn settle_dirs(
        &self,
        staged: &[StagedUpload],
        pending: &[usize],
    ) -> Result<(), DestError> {
        tokio::time::sleep(TEMP_SETTLE_WAIT).await;
        let mut dirs: Vec<String> = pending
            .iter()
            .map(|&i| split_path(&staged[i].dst_path).0)
            .collect();
        dirs.sort();
        dirs.dedup();
        for dir in &dirs {
            // 强制刷新要读一次云端目录（计配额），只在这个少见的回退路径里做
            match self.client.list_sub_files(dir, true).await {
                Ok(_) => {}
                Err(e @ Cd2Error::RiskControl(_)) => return Err(e.into_dest()),
                Err(e) => tracing::debug!(error = %e, %dir, "刷新目录失败"),
            }
        }
        Ok(())
    }

    /// 单个发布：把临时文件改成正式名；目标已存在时按大小决定认领还是覆盖。
    async fn publish_one(
        &self,
        temp_path: &str,
        dst_path: &str,
        size: u64,
    ) -> Result<UploadOutcome, DestError> {
        let (dir, name) = split_path(dst_path);
        match self.client.rename(temp_path, &name).await {
            Ok(()) => Ok(UploadOutcome { size: size as i64 }),
            Err(e) => {
                // 目标已存在（expect_existing 判断有误，或并发）：
                // 大小一致就认领，否则删掉再改名一次。
                let found = self
                    .client
                    .find(&join_path(&dir, &name))
                    .await
                    .map_err(|e| e.into_dest())?;
                tracing::debug!(
                    error = %e,
                    temp = %temp_path,
                    local = size,
                    remote = found.as_ref().map(|f| f.size),
                    "单个改名失败，回查正式名"
                );
                if let Some(entry) = found {
                    if entry.size.max(0) as u64 == size {
                        // 认领之后临时文件就是多余的；CD2 一时找不到它也不影响正式名
                        match self.client.delete(temp_path).await {
                            Ok(()) | Err(Cd2Error::NotFound(_)) => {}
                            Err(e) => return Err(e.into_dest()),
                        }
                        return Ok(UploadOutcome { size: size as i64 });
                    }
                    // 要删掉正式名再改名，前提是目录刷新之后临时文件确实还在：
                    // 不在还删的话，改名会再失败一次，旧版本没了、新版本卡在临时名上，两头落空。
                    if self
                        .client
                        .find(temp_path)
                        .await
                        .map_err(|e| e.into_dest())?
                        .is_none()
                    {
                        return Err(DestError::Transient(format!(
                            "云端已有同名但大小不同的文件，而刚上传的临时文件还没出现在目录列表里；\
                             已保留旧文件不做覆盖，下一轮会重试"
                        )));
                    }
                    self.client
                        .delete(&join_path(&dir, &name))
                        .await
                        .map_err(|e2| e2.into_dest())?;
                    self.client
                        .rename(temp_path, &name)
                        .await
                        .map_err(|e2| e2.into_dest())?;
                    return Ok(UploadOutcome { size: size as i64 });
                }
                Err(e.into_dest())
            }
        }
    }
}

#[async_trait]
impl Destination for Cd2Destination {
    async fn probe(&self) -> Result<ProbeReport, DestError> {
        let system = self.client.system_info().await.map_err(|e| e.into_dest())?;
        if !system.system_ready {
            return Err(DestError::Other(format!(
                "CD2 未就绪: {}",
                system.system_message.clone().unwrap_or_default()
            )));
        }

        let runtime = self.client.runtime_info().await.ok();
        let mut permissions = None;
        let mut token_root = None;
        let mut token_info_error = None;
        if let Some(token) = &self.token {
            match self.client.token_info(token).await {
                Ok(info) => {
                    token_root = if info.root_dir.is_empty() {
                        None
                    } else {
                        Some(info.root_dir.clone())
                    };
                    if let Some(p) = &info.permissions {
                        permissions = Some(PermissionSummary {
                            list: p.allow_list,
                            read: p.allow_read,
                            create_folder: p.allow_create_folder,
                            create_file: p.allow_create_file,
                            write: p.allow_write,
                            rename: p.allow_rename,
                            delete: p.allow_delete,
                            transfer_tasks: p.allow_get_transfer_tasks,
                        });
                    }
                }
                Err(e) => token_info_error = Some(e.to_string()),
            }
        }

        // 缺的权限：先从令牌信息里算，再用一次真实的「查传输任务」调用兜底
        // （令牌信息接口不一定可用，但上传完成与否必须靠任务列表判断）
        let mut missing: Vec<String> = permissions
            .as_ref()
            .map(|p| p.missing().iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();
        match self.client.upload_tasks("__permission_probe__").await {
            Ok(_) => {}
            Err(Cd2Error::PermissionDenied(_)) => {
                if !missing.iter().any(|m| m == "查看传输任务") {
                    missing.push("查看传输任务".to_string());
                }
            }
            Err(_) => {}
        }

        let root_entry = self
            .client
            .find(&self.root)
            .await
            .map_err(|e| e.into_dest())?;
        let root_exists = root_entry.as_ref().map(|f| f.is_directory).unwrap_or(false);
        let space = self.client.space(&self.root).await.ok().map(|s| SpaceView {
            total: s.total_space,
            used: s.used_space,
            free: s.free_space,
        });

        Ok(ProbeReport {
            product: runtime
                .as_ref()
                .map(|r| r.product_name.clone())
                .unwrap_or_default(),
            version: runtime
                .as_ref()
                .map(|r| r.product_version.clone())
                .unwrap_or_default(),
            cloud_api_version: runtime
                .as_ref()
                .map(|r| r.cloud_api_version.clone())
                .unwrap_or_default(),
            root_exists,
            root_path: self.root.clone(),
            permissions,
            token_root,
            space,
            missing,
            token_info_error,
        })
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>, DestError> {
        let files = self
            .client
            .list_sub_files(path, false)
            .await
            .map_err(|e| e.into_dest())?;
        Ok(files.iter().map(to_remote_entry).collect())
    }

    async fn stat(&self, path: &str) -> Result<Option<RemoteEntry>, DestError> {
        Ok(self
            .client
            .find(path)
            .await
            .map_err(|e| e.into_dest())?
            .as_ref()
            .map(to_remote_entry))
    }

    async fn ensure_dir(&self, path: &str) -> Result<(), DestError> {
        self.client
            .ensure_dir(path)
            .await
            .map_err(|e| e.into_dest())
    }

    async fn upload(&self, req: UploadRequest<'_>) -> Result<UploadOutcome, DestError> {
        let staged = self.stage_upload(req).await?;
        let mut out = self
            .commit_batch(vec![staged], &Arc::new(AtomicBool::new(false)))
            .await?;
        out.pop()
            .unwrap_or_else(|| Err(DestError::Other("上传没有返回结果".to_string())))
    }

    async fn stage_upload(&self, req: UploadRequest<'_>) -> Result<StagedUpload, DestError> {
        let (dir, name) = split_path(req.dst_path);
        let temp_name = format!("{name}.bmpart");
        let temp_path = join_path(&dir, &temp_name);

        // 1. 建临时文件；父目录可能刚被删掉，补建一次再试
        let handle = match self.client.create_file(&dir, &temp_name).await {
            Ok(h) => h,
            Err(Cd2Error::NotFound(msg)) => {
                self.client
                    .ensure_dir(&dir)
                    .await
                    .map_err(|e| e.into_dest())?;
                self.client
                    .create_file(&dir, &temp_name)
                    .await
                    .map_err(|e| {
                        let _ = msg;
                        e.into_dest()
                    })?
            }
            Err(e) => return Err(e.into_dest()),
        };

        // 2. 写数据（只写，不等 CD2 传到 115）
        let written = self
            .client
            .write_stream(
                handle,
                req.reader,
                req.immediate,
                req.progress.clone(),
                req.cancel.clone(),
            )
            .await;
        let sent = match written {
            Ok(n) => n,
            Err(e) => {
                let err = e.into_dest();
                // 写失败要清掉半截临时文件（风控命中时不再发请求）
                if !matches!(err, DestError::RiskControl(_)) {
                    let _ = self.client.delete(&temp_path).await;
                }
                return Err(err);
            }
        };

        // 2b. 已知长度时，先核对实际发送的字节数
        if let Some(expected) = req.expected_len {
            if expected != sent {
                let _ = self.client.delete(&temp_path).await;
                return Err(DestError::Transient(format!(
                    "发送字节数不匹配：预计 {expected}，实际 {sent}"
                )));
            }
        }

        Ok(StagedUpload {
            dst_path: req.dst_path.to_string(),
            temp_path,
            size: sent,
            expect_existing: req.expect_existing,
        })
    }

    async fn commit_uploads(
        &self,
        staged: Vec<StagedUpload>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Result<UploadOutcome, DestError>>, DestError> {
        self.commit_batch(staged, cancel).await
    }

    async fn delete(&self, path: &str) -> Result<(), DestError> {
        match self.client.delete(path).await {
            Ok(()) | Err(Cd2Error::NotFound(_)) => Ok(()),
            Err(e) => Err(e.into_dest()),
        }
    }

    async fn read_small(&self, path: &str, max_bytes: usize) -> Result<Vec<u8>, DestError> {
        let info = self
            .client
            .download_url_path(path)
            .await
            .map_err(|e| e.into_dest())?;
        let url = super::client::assemble_download_url(self.client.address(), &info);
        http_get_limited(&self.http, &url, max_bytes).await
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
        let info = self
            .client
            .download_url_path(path)
            .await
            .map_err(|e| e.into_dest())?;
        let url = super::client::assemble_download_url(self.client.address(), &info);
        http_stream_to_writer(&self.http, &url, &mut *writer, &progress, &cancel).await
    }
}

/// 将非 2xx 的 HTTP 响应归类到统一的 DestError（识别风控、缺读权限和不存在）。
async fn classify_http_error(
    status: hyper::StatusCode,
    mut body: hyper::body::Incoming,
) -> DestError {
    let mut snippet = Vec::new();
    while snippet.len() < 2048 {
        match tokio::time::timeout(Duration::from_secs(5), body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    let take = (2048 - snippet.len()).min(data.len());
                    snippet.extend_from_slice(&data[..take]);
                }
            }
            _ => break,
        }
    }
    let text = String::from_utf8_lossy(&snippet).trim().to_string();
    let combined = if text.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {}", text.replace('\n', " "))
    };
    if status.as_u16() == 405 || status.as_u16() == 429 || is_risk_control(&combined) {
        return DestError::RiskControl(format!("CD2 下载命中风控/限流 ({combined})"));
    }
    if status.as_u16() == 404 {
        return DestError::NotFound(format!("云端文件不存在 ({combined})"));
    }
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return DestError::Permission(format!(
            "CD2 拒绝读取该文件，请确认令牌已勾选「读取/下载」权限 ({combined})"
        ));
    }
    DestError::Transient(format!("CD2 下载失败: {combined}"))
}

/// 通过 CD2 的 /static 端点读回小文件内容（不碰 115 直链）。
async fn http_get_limited(
    client: &HttpClient,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, DestError> {
    let uri: hyper::Uri = url
        .parse()
        .map_err(|e| DestError::Other(format!("下载地址不合法: {e}")))?;
    let resp = tokio::time::timeout(Duration::from_secs(60), client.get(uri))
        .await
        .map_err(|_| DestError::Transient("连接 CD2 下载地址超时".to_string()))?
        .map_err(|e| DestError::Transient(format!("连接 CD2 下载地址失败: {e}")))?;
    if !resp.status().is_success() {
        return Err(classify_http_error(resp.status(), resp.into_body()).await);
    }
    let mut body = resp.into_body();
    let mut out: Vec<u8> = Vec::new();
    while let Some(frame) = tokio::time::timeout(DOWNLOAD_IDLE_TIMEOUT, body.frame())
        .await
        .map_err(|_| DestError::Transient("读取下载内容超时".to_string()))?
    {
        let frame = frame.map_err(|e| DestError::Transient(format!("读取下载内容失败: {e}")))?;
        if let Some(data) = frame.data_ref() {
            if out.len() + data.len() > max_bytes {
                return Err(DestError::Other(format!(
                    "文件超过读取上限（{max_bytes} 字节）"
                )));
            }
            out.extend_from_slice(data);
        }
    }
    Ok(out)
}

/// 通过 CD2 的 /static 端点流式下载到任意 AsyncWrite（不碰 115 直链）。
async fn http_stream_to_writer(
    client: &HttpClient,
    url: &str,
    writer: &mut (dyn AsyncWrite + Send + Unpin),
    progress: &AtomicU64,
    cancel: &AtomicBool,
) -> Result<u64, DestError> {
    let uri: hyper::Uri = url
        .parse()
        .map_err(|e| DestError::Other(format!("下载地址不合法: {e}")))?;

    let req_fut = client.get(uri);
    tokio::pin!(req_fut);
    let head_deadline = Instant::now() + Duration::from_secs(60);
    let resp = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(DestError::Other("下载已取消".to_string()));
        }
        if Instant::now() > head_deadline {
            return Err(DestError::Transient("连接 CD2 下载地址超时".to_string()));
        }
        tokio::select! {
            r = &mut req_fut => break r.map_err(|e| DestError::Transient(format!("连接 CD2 下载地址失败: {e}")))?,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    };

    if !resp.status().is_success() {
        return Err(classify_http_error(resp.status(), resp.into_body()).await);
    }

    let mut body = resp.into_body();
    let mut total: u64 = 0;
    loop {
        let frame_fut = body.frame();
        tokio::pin!(frame_fut);
        let chunk_deadline = Instant::now() + DOWNLOAD_IDLE_TIMEOUT;
        let next = loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(DestError::Other("下载已取消".to_string()));
            }
            if Instant::now() > chunk_deadline {
                return Err(DestError::Transient(format!(
                    "下载读取超时（已下载 {total} 字节）"
                )));
            }
            tokio::select! {
                f = &mut frame_fut => break f,
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        };
        match next {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    if !data.is_empty() {
                        writer
                            .write_all(data)
                            .await
                            .map_err(|e| DestError::Other(format!("写入恢复数据失败: {e}")))?;
                        total += data.len() as u64;
                        progress.store(total, Ordering::Relaxed);
                    }
                }
            }
            Some(Err(e)) => {
                return Err(DestError::Transient(format!(
                    "读取下载流失败（已下载 {total} 字节）: {e}"
                )));
            }
            None => break,
        }
    }
    writer
        .flush()
        .await
        .map_err(|e| DestError::Other(format!("刷盘/刷新恢复流失败: {e}")))?;
    writer
        .shutdown()
        .await
        .map_err(|e| DestError::Other(format!("关闭恢复输出流失败: {e}")))?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 根路径必须以斜杠开头() {
        let secret = DestSecret::Token { token: "t".into() };
        let policy = Policy::default();
        assert!(Cd2Destination::new("http://x:1", secret.clone(), "115open", &policy).is_err());
        assert!(Cd2Destination::new("http://x:1", secret, "/115open/", &policy).is_ok());
    }
}
