// 任务运行器：全局串行执行，负责运行记录、日志、取消和风控冷却。
//
// 单实例部署，所以用一个工作协程 + 队列就够；同一任务不会并发跑。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use tokio::sync::{Mutex, mpsc};

use crate::cd2::Cd2Destination;
use crate::config::Config;
use crate::jobs::restore::{RestoreCtx, RestorePlan};
use crate::jobs::{RunAbort, RunCtx, archive, mirror, mysql, restore};
use crate::manifest;
use crate::model::{
    ArchiveOptions, DestSecret, JobKind, JobSecret, MirrorOptions, MysqlOptions, RestoreStats,
};
use crate::secrets::Sealer;
use crate::store::{Store, now};

/// 风控冷却的存储键。
const COOLDOWN_KEY: &str = "cooldown_until";

enum WorkItem {
    Drill {
        job_id: i64,
        identity: String,
        scheduled: bool,
    },
    Backup {
        job_id: i64,
        trigger: String,
    },
    Restore {
        restore_id: i64,
        log_path: std::path::PathBuf,
        plan: Box<RestorePlan>,
    },
}

#[derive(Clone)]
pub struct Runner {
    inner: Arc<Inner>,
}

struct Inner {
    store: Arc<Store>,
    sealer: Arc<Sealer>,
    config: Config,
    tx: mpsc::Sender<WorkItem>,
    serial: Mutex<()>,
    current: Mutex<Option<(i64, RunCtx)>>,
    /// 正在跑或排队中的备份任务
    active: Mutex<HashMap<i64, String>>,
    /// 正在跑的备份任务 → 取消标志
    cancels: Mutex<HashMap<i64, Arc<AtomicBool>>>,
    /// 正在跑或排队中的恢复任务
    active_restores: Mutex<HashSet<i64>>,
    /// 正在跑或排队中的恢复任务 → 取消标志
    restore_cancels: Mutex<HashMap<i64, Arc<AtomicBool>>>,
}

impl Runner {
    /// 手动上传不插入备份队列，但和备份、恢复共用云端写入名额。
    pub fn try_upload(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.inner.serial.try_lock().ok()
    }

    pub fn start(store: Arc<Store>, sealer: Arc<Sealer>, config: Config) -> Runner {
        let (tx, mut rx) = mpsc::channel::<WorkItem>(64);
        let inner = Arc::new(Inner {
            store,
            sealer,
            config,
            tx,
            serial: Mutex::new(()),
            current: Mutex::new(None),
            active: Mutex::new(HashMap::new()),
            cancels: Mutex::new(HashMap::new()),
            active_restores: Mutex::new(HashSet::new()),
            restore_cancels: Mutex::new(HashMap::new()),
        });
        let runner = Runner {
            inner: inner.clone(),
        };
        tokio::spawn(async move {
            while let Some(item) = rx.recv().await {
                let _guard = inner.serial.lock().await;
                let worker = Runner {
                    inner: inner.clone(),
                };
                match item {
                    WorkItem::Drill {
                        job_id,
                        identity,
                        scheduled,
                    } => {
                        let outcome = worker.run_drill(job_id, &identity, scheduled).await;
                        let summary = match outcome {
                            Ok(msg) => msg,
                            Err(RunAbort::Cancelled) => "已取消".into(),
                            Err(reason) => {
                                let event = if matches!(reason, RunAbort::RiskControl(_)) {
                                    set_cooldown(
                                        &inner.store,
                                        now() + inner.store.policy().cooldown_minutes as i64 * 60,
                                    );
                                    "恢复演练触发风控冷却"
                                } else {
                                    "恢复演练失败"
                                };
                                worker.alert(format!("任务 #{job_id} {event}"));
                                format!("未通过 · {}", reason.status_message().1)
                            }
                        };
                        if let Err(e) = inner.store.finish_drill(job_id, &summary, scheduled) {
                            tracing::warn!(job_id, "无法保存演练结果：{e}");
                        }
                        inner.cancels.lock().await.remove(&job_id);
                        inner.active.lock().await.remove(&job_id);
                    }
                    WorkItem::Backup { job_id, trigger } => {
                        if let Err(e) = worker.run_job(job_id, &trigger).await {
                            tracing::error!(job_id, "任务执行失败: {e}");
                            worker.alert(format!("任务 #{job_id} 启动失败"));
                            // 启动阶段失败也应出现在仪表盘。进入 run_job 的执行阶段后由 finish 写终态。
                            if let Ok(id) = inner.store.start_run(job_id, &trigger, "")
                            {
                                let _ = inner.store.finish_run(id, "failed", &Default::default(), Some("任务启动失败，请检查目的地凭据和服务日志"));
                            }
                        }
                        *inner.current.lock().await = None;
                        inner.active.lock().await.remove(&job_id);
                    }
                    WorkItem::Restore {
                        restore_id,
                        log_path,
                        plan,
                    } => {
                        if let Err(e) = worker.run_restore(restore_id, &log_path, *plan).await {
                            tracing::error!(restore_id, "恢复任务执行失败: {e}");
                        }
                        inner.active_restores.lock().await.remove(&restore_id);
                        inner.restore_cancels.lock().await.remove(&restore_id);
                    }
                }
            }
        });
        runner
    }

    fn alert(&self, event: String) {
        crate::alerts::notify(&self.inner.store, &self.inner.sealer, event);
    }

    pub async fn file_progress(&self, id: i64, rel: &str, size: u64) -> Option<serde_json::Value> {
        self.inner
            .current
            .lock()
            .await
            .as_ref()
            .filter(|(job, _)| *job == id)
            .and_then(|(_, ctx)| ctx.file_progress(rel, size))
    }

    pub async fn progress(&self, id: i64) -> Option<serde_json::Value> {
        self.inner
            .current
            .lock()
            .await
            .as_ref()
            .filter(|(job, _)| *job == id)
            .map(|(_, ctx)| ctx.progress())
    }

    pub async fn enqueue_drill(
        &self,
        job_id: i64,
        identity: String,
        scheduled: bool,
    ) -> Result<(), String> {
        if get_cooldown(&self.inner.store).is_some_and(|t| t > now()) {
            return Err("风控冷却中，稍后再演练".into());
        }
        let mut active = self.inner.active.lock().await;
        if active.contains_key(&job_id) {
            return Err("任务正在运行或排队中".into());
        }
        if scheduled
            && !self
                .inner
                .store
                .drill_status(job_id)?
                .1
                .is_some_and(|at| at <= now())
        {
            return Err("尚未到演练时间".into());
        }
        let slot = self
            .inner
            .tx
            .try_reserve()
            .map_err(|_| "队列繁忙，请稍后重试")?;
        active.insert(job_id, "drill".into());
        self.inner
            .cancels
            .lock()
            .await
            .insert(job_id, Arc::default());
        slot.send(WorkItem::Drill {
            job_id,
            identity,
            scheduled,
        });
        Ok(())
    }

    async fn run_drill(
        &self,
        id: i64,
        identity: &str,
        scheduled: bool,
    ) -> Result<String, RunAbort> {
        let store = &self.inner.store;
        let job = store
            .get_job(id)
            .map_err(RunAbort::Error)?
            .ok_or_else(|| RunAbort::Error("任务不存在".into()))?;
        let cancel = self
            .inner
            .cancels
            .lock()
            .await
            .get(&id)
            .cloned()
            .ok_or(RunAbort::Cancelled)?;
        if cancel.load(std::sync::atomic::Ordering::Relaxed)
            || get_cooldown(store).is_some_and(|t| t > now())
            || (scheduled
                && (!job.enabled || store.drill_status(id).map_err(RunAbort::Error)?.0 == 0))
        {
            return Err(RunAbort::Cancelled);
        }
        let invalid = || RunAbort::Error("请核对目的地配置和凭据".into());
        let row = store
            .get_destination(job.destination_id)
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        let cfg = row.config().map_err(|_| invalid())?;
        let secret = decrypt_dest_secret(&self.inner.sealer, &row).map_err(|_| invalid())?;
        let dest = Cd2Destination::new(&cfg.address, secret, &cfg.root, &store.policy())
            .map_err(|_| invalid())?;
        crate::drill::run(store, &job, &cfg.root, &dest, identity, cancel).await
    }

    /// 排入队列。已在跑或排队时返回错误。
    pub async fn enqueue(&self, job_id: i64, trigger: &str) -> Result<(), String> {
        {
            let mut active = self.inner.active.lock().await;
            if active.contains_key(&job_id) {
                return Err("任务正在运行或排队中".to_string());
            }
            active.insert(job_id, trigger.to_string());
        }
        if let Err(e) = self
            .inner
            .tx
            .send(WorkItem::Backup {
                job_id,
                trigger: trigger.to_string(),
            })
            .await
        {
            self.inner.active.lock().await.remove(&job_id);
            return Err(format!("任务队列不可用: {e}"));
        }
        tracing::info!(job_id, trigger, "任务已排队");
        Ok(())
    }

    /// 将灾难恢复计划排入全局串行队列（与备份互斥）。
    pub async fn enqueue_restore(&self, plan: RestorePlan) -> Result<i64, String> {
        let log_dir = self.inner.config.log_dir();
        std::fs::create_dir_all(&log_dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let mut suffix = [0u8; 3];
        rand::fill(&mut suffix[..]);
        let log_path = log_dir.join(format!("restore-{stamp}-{}.log", hex::encode(suffix)));

        let summary_json = serde_json::to_string(&plan.summary())
            .map_err(|e| format!("恢复摘要序列化失败: {e}"))?;
        let restore_id = self
            .inner
            .store
            .create_restore(&summary_json, &log_path.display().to_string())?;

        let cancel = Arc::new(AtomicBool::new(false));
        self.inner.active_restores.lock().await.insert(restore_id);
        self.inner
            .restore_cancels
            .lock()
            .await
            .insert(restore_id, cancel);

        if let Err(e) = self
            .inner
            .tx
            .send(WorkItem::Restore {
                restore_id,
                log_path,
                plan: Box::new(plan),
            })
            .await
        {
            self.inner.active_restores.lock().await.remove(&restore_id);
            self.inner.restore_cancels.lock().await.remove(&restore_id);
            let _ = self.inner.store.finish_restore(
                restore_id,
                "failed",
                &RestoreStats::default(),
                Some(&format!("恢复队列不可用: {e}")),
            );
            return Err(format!("恢复队列不可用: {e}"));
        }
        tracing::info!(restore_id, "灾难恢复任务已排队");
        Ok(restore_id)
    }

    pub async fn stop_drill(&self, id: i64) -> Result<(), String> {
        // 复核队列中的任务类型，避免过期的演练弹窗取消下一轮备份。
        let active = self.inner.active.lock().await;
        if !active.get(&id).is_some_and(|kind| kind == "drill") {
            return Err("演练已经结束".into());
        }
        self.stop(id).await
    }

    /// 请求停止正在跑的任务。
    pub async fn stop(&self, job_id: i64) -> Result<(), String> {
        let cancels = self.inner.cancels.lock().await;
        match cancels.get(&job_id) {
            Some(flag) => {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            None => Err("任务没有在运行".to_string()),
        }
    }

    /// 请求停止正在跑或排队中的恢复任务。
    pub async fn stop_restore(&self, restore_id: i64) -> Result<(), String> {
        let cancels = self.inner.restore_cancels.lock().await;
        match cancels.get(&restore_id) {
            Some(flag) => {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            None => Err("该恢复任务没有在运行或排队".to_string()),
        }
    }

    pub async fn is_active(&self, job_id: i64) -> bool {
        self.inner.active.lock().await.contains_key(&job_id)
    }

    pub async fn has_trigger(&self, job_id: i64, handle: &str) -> bool {
        self.inner.active.lock().await.get(&job_id).is_some_and(|v| v == handle)
    }

    pub async fn is_restore_active(&self, restore_id: i64) -> bool {
        self.inner
            .active_restores
            .lock()
            .await
            .contains(&restore_id)
    }

    async fn run_job(&self, job_id: i64, trigger: &str) -> Result<(), String> {
        let store = self.inner.store.clone();
        let job = store
            .get_job(job_id)?
            .ok_or_else(|| "任务不存在".to_string())?;
        let policy = store.policy();

        // 定时触发时遵守冷却；手动触发允许，但会先警告。
        if let Some(until) = get_cooldown(&store) {
            if until > now() {
                let until_text = chrono::DateTime::from_timestamp(until, 0)
                    .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
                    .unwrap_or_else(|| "稍后".to_string());
                if trigger.starts_with("api-") {
                    return Err("风控冷却中，跳过接口触发的任务".into());
                }
                if trigger == "schedule" {
                    tracing::warn!(job_id, "处于风控冷却期（到 {until_text}），跳过本轮");
                    return Ok(());
                }
            }
        }

        // 只省略首次投递前的空定时轮次。手动和接口触发仍可查到运行记录。
        if trigger == "schedule" && mirror::waiting_for_push(&store, &job).await
            && store.check_api_source(&job, &self.inner.config.data_dir).is_ok()
        {
            return Ok(());
        }

        // 目的地
        let dest_row = store
            .get_destination(job.destination_id)?
            .ok_or_else(|| "任务用的目的地已被删除".to_string())?;
        let dest_cfg = dest_row.config()?;
        let secret = decrypt_dest_secret(&self.inner.sealer, &dest_row)?;

        // 日志文件
        let log_dir = self.inner.config.log_dir();
        std::fs::create_dir_all(&log_dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let log_path = log_dir.join(format!("job{job_id}-{stamp}.log"));
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| format!("创建运行日志失败: {e}"))?;

        let run_id = store.start_run(job_id, trigger, &log_path.display().to_string())?;
        let cancel = Arc::new(AtomicBool::new(false));
        self.inner
            .cancels
            .lock()
            .await
            .insert(job_id, cancel.clone());
        let ctx = RunCtx::new(run_id, &job.name, policy.clone(), cancel, log_file);
        *self.inner.current.lock().await = Some((job_id, ctx.clone()));

        ctx.info(format!(
            "开始运行：{}（{}，目的地 {} {}，远端目录 {}）",
            job.name, job.kind, dest_row.name, dest_cfg.address, job.remote_dir
        ));

        // 每次实际执行（含定时触发）复核授权路径，防止注册后改成指向其他目录的链接。
        if let Err(e) = store.check_api_source(&job, &self.inner.config.data_dir) {
            self.alert(format!("任务 #{job_id} 配置检查失败"));
            finish(&store, &ctx, run_id, Err(RunAbort::Error(e)));
            self.inner.cancels.lock().await.remove(&job_id);
            return Ok(());
        }

        let destination: std::sync::Arc<dyn crate::destination::Destination> =
            match Cd2Destination::new(&dest_cfg.address, secret, &dest_cfg.root, &policy) {
                Ok(d) => std::sync::Arc::new(d),
                Err(e) => {
                    self.alert(format!("任务 #{job_id} 目的地不可用"));
                    finish(
                        &store,
                        &ctx,
                        run_id,
                        Err(RunAbort::Error(format!("目的地不可用: {e}"))),
                    );
                    self.inner.cancels.lock().await.remove(&job_id);
                    return Ok(());
                }
            };

        let kind = match job.kind() {
            Ok(k) => k,
            Err(e) => {
                self.alert(format!("任务 #{job_id} 配置检查失败"));
                finish(&store, &ctx, run_id, Err(RunAbort::Error(e)));
                self.inner.cancels.lock().await.remove(&job_id);
                return Ok(());
            }
        };

        let result = match kind {
            JobKind::Mirror => match serde_json::from_str::<MirrorOptions>(&job.options_json) {
                Ok(opts) => {
                    mirror::run(&ctx, &destination, &store, job_id, &job.remote_dir, &opts).await
                }
                Err(e) => Err(RunAbort::Error(format!("任务参数损坏: {e}"))),
            },
            JobKind::Archive => match serde_json::from_str::<ArchiveOptions>(&job.options_json) {
                Ok(opts) => {
                    archive::run(
                        &ctx,
                        destination.as_ref(),
                        &store,
                        job_id,
                        &job.remote_dir,
                        &opts,
                        job.keep,
                    )
                    .await
                }
                Err(e) => Err(RunAbort::Error(format!("任务参数损坏: {e}"))),
            },
            JobKind::Mysql => {
                let opts = serde_json::from_str::<MysqlOptions>(&job.options_json);
                let secret = decrypt_job_secret(&self.inner.sealer, job.secret_sealed.as_deref());
                match (opts, secret) {
                    (Ok(opts), Ok(secret)) => {
                        mysql::run(
                            &ctx,
                            &destination,
                            &store,
                            job_id,
                            &job.remote_dir,
                            &opts,
                            &secret,
                            job.keep,
                        )
                        .await
                    }
                    (Err(e), _) => Err(RunAbort::Error(format!("任务参数损坏: {e}"))),
                    (_, Err(e)) => Err(RunAbort::Error(e)),
                }
            }
        };

        // 风控：整轮停止并写冷却
        if let Err(RunAbort::RiskControl(msg)) = &result {
            let until = now() + (policy.cooldown_minutes as i64) * 60;
            set_cooldown(&store, until);
            ctx.warn(format!(
                "触发风控/限流：{msg}；已设置 {} 分钟冷却，期间定时任务不会启动",
                policy.cooldown_minutes
            ));
        } else if result.is_ok() {
            // 备份成功后，若配置清单相对上次有变化则顺手同步一份到云端（失败仅告警）
            let in_cooldown = get_cooldown(&store).is_some_and(|until| until > now());
            if !in_cooldown {
                match manifest::sync_to_destination(
                    &store,
                    destination.as_ref(),
                    job.destination_id,
                    false,
                )
                .await
                {
                    Ok(out) => {
                        if out.uploaded {
                            ctx.info(format!(
                                "已自动同步配置清单到云端 {}",
                                out.record.remote_path
                            ));
                        }
                        if let Some(hint) = &out.record.cleanup_hint {
                            ctx.warn(format!("配置清单旧文件/目录清理：{hint}"));
                        }
                        if let Some(w) = &out.warning {
                            ctx.warn(format!("自动同步配置清单：{w}"));
                        }
                    }
                    Err(e) => {
                        ctx.warn(format!("自动同步配置清单到云端失败（不影响本次备份）：{e}"))
                    }
                }
            }
        }

        if matches!(result, Err(RunAbort::RiskControl(_))) {
            self.alert(format!(
                "任务 #{job_id} 触发风控，冷却 {} 分钟",
                policy.cooldown_minutes
            ));
        } else if !matches!(result, Err(RunAbort::Cancelled))
            && (result.is_err() || ctx.stats_snapshot().failed > 0)
        {
            self.alert(format!("任务 #{job_id} 备份失败或部分失败"));
        }
        finish(&store, &ctx, run_id, result);
        self.inner.cancels.lock().await.remove(&job_id);
        Ok(())
    }

    async fn run_restore(
        &self,
        restore_id: i64,
        log_path: &std::path::Path,
        plan: RestorePlan,
    ) -> Result<(), String> {
        let store = self.inner.store.clone();
        let policy = store.policy();
        let cancel = self
            .inner
            .restore_cancels
            .lock()
            .await
            .get(&restore_id)
            .cloned()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .map_err(|e| format!("创建恢复日志失败: {e}"))?;
        let ctx = RestoreCtx::new(
            restore_id,
            policy.clone(),
            cancel.clone(),
            log_file,
            Some(store.clone()),
        );

        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            finish_restore(&store, &ctx, restore_id, Err(RunAbort::Cancelled));
            return Ok(());
        }

        store.mark_restore_running(restore_id)?;
        ctx.info(format!(
            "开始灾难恢复：CD2 {}，根路径 {}，共 {} 个数据项{}",
            plan.address,
            plan.root,
            plan.items.len(),
            if plan.import_config.is_some() {
                "（含配置清单还原）"
            } else {
                ""
            }
        ));

        let destination =
            match Cd2Destination::new(&plan.address, plan.secret.clone(), &plan.root, &policy) {
                Ok(d) => d,
                Err(e) => {
                    finish_restore(
                        &store,
                        &ctx,
                        restore_id,
                        Err(RunAbort::Error(format!("云盘连接配置无效: {e}"))),
                    );
                    return Ok(());
                }
            };

        let result = restore::run_plan(&ctx, &destination, &store, &self.inner.sealer, &plan).await;

        if let Err(RunAbort::RiskControl(msg)) = &result {
            let until = now() + (policy.cooldown_minutes as i64) * 60;
            set_cooldown(&store, until);
            self.alert(format!("恢复 #{restore_id} 触发风控冷却"));
            ctx.warn(format!(
                "恢复期间触发风控/限流：{msg}；已设置 {} 分钟冷却，期间定时备份不会启动",
                policy.cooldown_minutes
            ));
        }

        finish_restore(&store, &ctx, restore_id, result);
        Ok(())
    }
}

fn finish_restore(store: &Store, ctx: &RestoreCtx, restore_id: i64, result: Result<(), RunAbort>) {
    let stats = ctx.stats_snapshot();
    let (status, error) = match &result {
        Ok(()) => {
            if stats.failed > 0 {
                (
                    "partial",
                    Some(format!("{} 个文件或恢复项失败，其余已完成", stats.failed)),
                )
            } else {
                ("success", None)
            }
        }
        Err(abort) => {
            let (status, message) = abort.status_message();
            (status, Some(message))
        }
    };
    ctx.info(format!(
        "恢复统计：完成项 {}/{}，下载/还原 {} 个（{}），跳过 {}，导入配置任务 {}，回填索引 {}，失败 {}",
        stats.items_done,
        stats.items_total,
        stats.files_restored,
        crate::jobs::mirror::human(stats.bytes_restored),
        stats.skipped,
        stats.jobs_imported,
        stats.files_indexed,
        stats.failed
    ));
    ctx.info(match status {
        "success" => "本次恢复结束：成功".to_string(),
        "cancelled" => "本次恢复结束：已停止".to_string(),
        other => format!(
            "本次恢复结束：{}（{}）",
            other,
            error.clone().unwrap_or_default()
        ),
    });
    if let Err(e) = store.finish_restore(restore_id, status, &stats, error.as_deref()) {
        tracing::error!(restore_id, "写入恢复记录失败: {e}");
    }
}

fn finish(store: &Store, ctx: &RunCtx, run_id: i64, result: Result<(), RunAbort>) {
    let stats = ctx.stats_snapshot();
    let (status, error) = match &result {
        Ok(()) => {
            if stats.failed > 0 {
                (
                    "partial",
                    Some(format!("{} 个文件失败，其余已完成", stats.failed)),
                )
            } else {
                ("success", None)
            }
        }
        Err(abort) => {
            let (status, message) = abort.status_message();
            (status, Some(message))
        }
    };
    ctx.info(format!(
        "统计：扫描 {}，需处理 {}，上传 {}（{}），认领 {}，跳过 {}，删除 {}，失败 {}",
        stats.scanned,
        stats.candidates,
        stats.uploaded,
        crate::jobs::mirror::human(stats.uploaded_bytes),
        stats.adopted,
        stats.skipped,
        stats.deleted,
        stats.failed
    ));
    ctx.info(match status {
        "success" => "本轮结束：成功".to_string(),
        "cancelled" => "本轮结束：已停止".to_string(),
        other => format!(
            "本轮结束：{}（{}）",
            other,
            error.clone().unwrap_or_default()
        ),
    });
    if let Err(e) = store.finish_run(run_id, status, &stats, error.as_deref()) {
        tracing::error!(run_id, "写入运行记录失败: {e}");
    }
}

fn decrypt_job_secret(sealer: &Sealer, sealed: Option<&str>) -> Result<JobSecret, String> {
    match sealed {
        None => Ok(JobSecret::default()),
        Some(s) => {
            let plain = sealer.open(s)?;
            serde_json::from_str(&plain).map_err(|e| format!("任务凭据损坏: {e}"))
        }
    }
}

fn decrypt_dest_secret(
    sealer: &Sealer,
    row: &crate::model::DestinationRow,
) -> Result<DestSecret, String> {
    let sealed = row
        .secret_sealed
        .as_deref()
        .ok_or_else(|| format!("目的地 {} 还没有配置凭据", row.name))?;
    let plain = sealer.open(sealed)?;
    serde_json::from_str(&plain).map_err(|e| format!("目的地凭据损坏: {e}"))
}

/// 当前冷却截止时间（unix 秒）。
pub fn get_cooldown(store: &Store) -> Option<i64> {
    store
        .get_setting(COOLDOWN_KEY)
        .ok()
        .flatten()
        .and_then(|s| s.parse::<i64>().ok())
}

pub fn set_cooldown(store: &Store, until: i64) {
    if let Err(e) = store.set_setting(COOLDOWN_KEY, &until.to_string()) {
        tracing::error!("写入冷却时间失败: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 首次投递前定时跳过但手动运行和挂载故障保留记录() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("inbox");
        std::fs::create_dir(&inbox).unwrap();
        let config = Config {
            data_dir: dir.path().to_owned(),
            inbound_dir: inbox.display().to_string(),
            smb_share: None,
            bind: String::new(),
            admin_password: None,
            log_level: String::new(),
        };
        let store = Arc::new(Store::open(&config.db_path()).unwrap());
        let sealer = Arc::new(Sealer::from_key([0; 32]));
        let secret = sealer.seal(r#"{"kind":"token","token":"test"}"#).unwrap();
        let dest = store.insert_destination(
            "测试", "clouddrive2", r#"{"address":"http://127.0.0.1:1","root":"/backup"}"#,
            Some(&secret),
        ).unwrap();
        let opts = serde_json::json!({"source":inbox.join("多设备备份"),"delete_local":true,"inbound":{}});
        let id = store.insert_job("多设备备份", true, "mirror", dest, "/backup", Some("0 * * * *"),
            None, &opts.to_string(), None).unwrap();
        store.manage(id, "pc", "test").unwrap();
        let runner = Runner::start(store.clone(), sealer, config);
        runner.run_job(id, "schedule").await.unwrap();
        assert!(store.list_runs(Some(id), 10).unwrap().is_empty());

        std::fs::remove_dir(&inbox).unwrap();
        runner.run_job(id, "schedule").await.unwrap();
        assert_eq!(store.list_runs(Some(id), 10).unwrap()[0].status, "failed");

        std::fs::create_dir(&inbox).unwrap();
        // 冷却中允许手动运行，同时避免测试连接外部服务同步清单。
        set_cooldown(&store, now() + 600);
        runner.run_job(id, "manual").await.unwrap();
        let runs = store.list_runs(Some(id), 10).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].status, "success");
    }
}
