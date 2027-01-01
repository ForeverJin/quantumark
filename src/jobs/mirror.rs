// 目录镜像：把本地目录增量同步到 115。
//
// 关键约束（来自项目文档里的风控记录）：
//   - 除「索引为空时的首次认领」外，不读远端目录；变化判断靠本地索引。
//   - 串行上传、文件之间留最小间隔；连续失败到阈值就整轮停。
//   - 同步删除只作用于索引里记录过、且位于本任务备份目录下的路径。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use globset::{Glob, GlobSet, GlobSetBuilder};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, ReadBuf};

use super::{
    LocalFile, RemoteDirCache, RunAbort, RunCtx, cleanup_pending, ensure_dir_cached, inbound,
    index_row, register_failure, remote_path_of, scan_local,
};
use crate::destination::{
    DestError, Destination, RemoteEntry, StagedUpload, UploadRequest, join_path, split_path,
};
use crate::model::{FileRow, MirrorOptions};
use crate::store::Store;

// 不写探测文件。在共享根不可用或权限不足时，仍走正常执行路径记录错误。
fn check_inbox(dir: &Path) -> std::io::Result<()> {
    std::fs::read_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
        // SAFETY: path 在调用期间保持有效且以 NUL 结尾。
        if unsafe { libc::access(path.as_ptr(), libc::R_OK | libc::W_OK | libc::X_OK) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

async fn first_push_pending(store: &Store, id: i64, source: &str) -> Result<bool, String> {
    if !store.awaiting_first_push(id)? {
        return Ok(false);
    }
    let root = PathBuf::from(source);
    tokio::task::spawn_blocking(move || {
        let Some(parent) = root.parent() else { return Ok(false) };
        check_inbox(parent).map_err(|e| format!("中转目录不可用，请检查挂载和权限：{}（{e}）", parent.display()))?;
        match std::fs::symlink_metadata(&root) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Ok(meta) if meta.is_dir() => {
                check_inbox(&root).map_err(|e| format!("计划目录不可用：{}（{e}）", root.display()))?;
                Ok(std::fs::read_dir(&root).is_ok_and(|mut entries| entries.next().is_none()))
            }
            _ => Ok(false),
        }
    }).await.map_err(|e| format!("检查中转目录失败: {e}"))?
}

/// 定时执行与界面共用同一个判断。异常交给实际运行记录，不能当作等待。
pub async fn waiting_for_push(store: &Store, job: &crate::model::JobRow) -> bool {
    if job.kind != "mirror" {
        return false;
    }
    let Ok(opts) = serde_json::from_str::<MirrorOptions>(&job.options_json) else {
        return false;
    };
    opts.inbound.is_some() && opts.delete_local && !opts.sync_delete && opts.local_trash.is_none()
        && first_push_pending(store, job.id, &opts.source).await.unwrap_or(false)
}

pub async fn run(
    ctx: &RunCtx,
    dest: &Arc<dyn Destination>,
    store: &Store,
    job_id: i64,
    remote_dir: &str,
    opts: &MirrorOptions,
) -> Result<(), RunAbort> {
    let policy = ctx.policy().clone();
    if opts.delete_local && opts.sync_delete {
        return Err(RunAbort::Error(
            "「上传后删除本地」和「同步删除云端」不能同时开启（一个删本地、一个删云端）"
                .to_string(),
        ));
    }
    // QuantumArk 保留目录（<root>/quantumark/）：任务是历史遗留的、远端目录本身落在保留目录内时，
    // 整体跳过并告警，绝不把它当用户数据同步/删除。新建/编辑任务已由接口拒绝这类配置。
    let dest_root = super::destination_root(store, job_id);
    let reserved = dest_root
        .as_deref()
        .map(|r| crate::manifest::is_reserved_path(r, remote_dir))
        .unwrap_or(false);
    if reserved {
        ctx.warn(format!(
            "任务远端目录 {remote_dir} 位于 QuantumArk 保留目录下，本轮整体跳过（请把任务改到保留目录之外）"
        ));
        return Ok(());
    }
    let skip_reserved_top = dest_root
        .as_deref()
        .map(|r| crate::manifest::covers_reserved_subtree(r, remote_dir))
        .unwrap_or(false);
    // 入站（投递队列）模式的硬约束：队列必须能排空（上传后删本地），
    // 且不能同时开同步删除（队列里的文件本来就不代表源端的完整集合）。
    if let Some(inbound) = &opts.inbound {
        if !opts.delete_local {
            return Err(RunAbort::Error(
                "多设备入站任务必须开启「上传后删除本地」：否则队列永远排不空".to_string(),
            ));
        }
        if opts.sync_delete {
            return Err(RunAbort::Error(
                "多设备入站任务不能开启「同步删除云端」：投递队列不包含源端完整文件列表"
                    .to_string(),
            ));
        }
        if opts.local_trash.is_some() {
            return Err(RunAbort::Error(
                "多设备入站任务不支持「移到本地回收目录」：队列必须排空".to_string(),
            ));
        }
        let _ = inbound;
    }
    let include = compile(&opts.include).map_err(RunAbort::Error)?;
    let exclude = compile(&opts.exclude).map_err(RunAbort::Error)?;

    // 1. 扫本地
    ctx.info(format!("开始扫描源目录 {}", opts.source));
    let root = Path::new(&opts.source).to_path_buf();
    if opts.inbound.is_some()
        && first_push_pending(store, job_id, &opts.source).await.map_err(RunAbort::Error)?
    {
        ctx.checkpoint()?;
        ctx.info("等待设备首次推送");
        return Ok(());
    }
    let cancel = ctx.cancel_flag();
    let is_inbound = opts.inbound.is_some();
    let scan = tokio::task::spawn_blocking(move || {
        scan_local(&root, &include, &exclude, &cancel, is_inbound)
    })
    .await
    .map_err(|e| RunAbort::Error(format!("扫描任务异常: {e}")))?
    .map_err(RunAbort::Error)?;
    ctx.checkpoint()?;

    if !scan.reports.is_empty() {
        consume_capacity_reports(ctx, store, job_id, Path::new(&opts.source), &scan.reports)?;
    }

    ctx.info(format!(
        "扫描完成：{} 个文件、{} 个目录（跳过符号链接 {}，按规则排除 {}，无法读取 {}）",
        scan.files.len(),
        scan.dirs,
        scan.skipped_symlinks,
        scan.skipped_excluded,
        scan.unreadable
    ));
    // 空队列也报告空间压力；在任何远端操作之前保存扫描信息。
    if let Some(inbound) = &opts.inbound {
        let free = inbound::free_bytes_of(&opts.source);
        ctx.with_stats(|s| {
            s.scanned = scan.files.len() as u64;
            s.free_bytes = free;
            s.pressure = inbound::is_pressured(inbound.reserve_bytes, free);
            s.scan_incomplete = scan.unreadable > 0;
            s.scan_at = Some(crate::store::now());
        });
    }
    // 中断残留是本任务自己的临时名，先清掉再谈内容（空队列稳态下通常是 0 行）
    cleanup_pending(ctx, dest.as_ref(), store, job_id, remote_dir).await?;

    if scan.unreadable > 0 {
        ctx.with_stats(|s| s.scan_incomplete = true);
    }

    if scan.files.is_empty() {
        if !is_inbound && scan.unreadable == 0 {
            ctx.with_stats(|s| s.local_bytes = Some(0));
        }
        ctx.warn("源目录里没有可备份的文件，本轮结束");
        // 共享里可能只剩下删除标记；删除是独立动作，不受「空目录不删除」的保护影响。
        // 入站任务必须走账本那条路（越权校验、信任检查都在里面），否则队列一空，
        // 客户端后续写的删除标记就会被无校验地执行。
        let local_rels: HashSet<&str> = HashSet::new();
        if scan.unreadable > 0 {
            // 读不出来的目录里可能还有文件：空队列 + 扫描不完整同样不能删。
            ctx.warn(format!(
                "扫描有 {} 处无法读取，本轮跳过删除标记的处理（标记保留，下一轮重新校验）",
                scan.unreadable
            ));
        } else if opts.inbound.is_some() {
            apply_inbound_tombstones(
                ctx,
                dest.as_ref(),
                store,
                job_id,
                remote_dir,
                &scan.tombstones,
                &local_rels,
            )
            .await?;
        } else {
            process_tombstones(
                ctx,
                dest.as_ref(),
                store,
                job_id,
                remote_dir,
                &scan.tombstones,
            )
            .await?;
        }
        return Ok(());
    }
    ctx.with_stats(|s| s.scanned = scan.files.len() as u64);

    // 2. 和索引比对
    let index: HashMap<String, FileRow> = store
        .load_files(job_id)
        .map_err(RunAbort::Error)?
        .into_iter()
        .map(|r| (r.rel.clone(), r))
        .collect();

    // 入站任务：把这一轮在源目录里见到的设备登记/刷新「最近可见时间」。
    // 删除标记的归属校验要靠这张表，所以必须在处理标记之前更新。
    if opts.inbound.is_some() {
        let ts = crate::store::now();
        let mut seen: Vec<String> = super::inbound::seen_devices(&scan.files)
            .into_iter()
            .collect();
        seen.sort();
        for name in seen {
            if store
                .register_inbound_device(job_id, &name, None)
                .is_err()
            {
                continue;
            }
            let _ = store.touch_inbound_device(job_id, &name, ts);
        }
    }

    // 入站任务的删除请求先于候选计算落地：否则同一个路径可能「本轮先上传、再删除」，
    // 白传一次还多一次风控面。普通镜像任务不走到这里。
    //
    // 扫描不完整时**不执行任何云端删除**：`local_rels` 缺了读不出来的目录，账本里
    // 「本地已不存在」的判断就不可信。标记文件原样保留，下一轮扫描完整后重新校验，
    // 已拒绝/待确认的条目也不受影响。
    let mut deleted_here: HashSet<String> = HashSet::new();
    if opts.inbound.is_some() {
        if scan.unreadable > 0 {
            ctx.warn(format!(
                "扫描有 {} 处无法读取，本轮跳过删除标记的处理（标记保留，下一轮重新校验）",
                scan.unreadable
            ));
            ctx.with_stats(|s| s.scan_incomplete = true);
        } else {
            let local_rels: HashSet<&str> = scan.files.iter().map(|f| f.rel.as_str()).collect();
            deleted_here = apply_inbound_tombstones(
                ctx,
                dest.as_ref(),
                store,
                job_id,
                remote_dir,
                &scan.tombstones,
                &local_rels,
            )
            .await?;
        }
    }

    let mut candidates: Vec<LocalFile> = Vec::new();
    let mut skipped: u64 = 0;
    // 本次不需要上传、但索引里已有确认记录的文件：开了删本地时可以直接清
    let mut already_in_cloud: Vec<LocalFile> = Vec::new();
    let mut local_bytes = 0u64;
    let mut reserved_skipped = 0u64;
    for f in &scan.files {
        // 本轮刚按删除标记删掉的路径（客户端又重新放回来了）：下一轮再当新文件传
        if deleted_here.contains(&f.rel) {
            continue;
        }
        let expected = remote_path_of(remote_dir, &f.rel);
        // 目标落在 QuantumArk 保留目录（<root>/quantumark/）下的本地文件绝不作为数据上传/认领
        if dest_root
            .as_deref()
            .map(|r| crate::manifest::is_reserved_path(r, &expected))
            .unwrap_or(false)
        {
            reserved_skipped += 1;
            continue;
        }
        local_bytes = local_bytes.saturating_add(f.size.max(0) as u64);
        match index.get(&f.rel) {
            Some(row) if same_version(row, f, &expected) => {
                skipped += 1;
                if opts.delete_local {
                    already_in_cloud.push(f.clone());
                }
            }
            _ => candidates.push(f.clone()),
        }
    }
    ctx.with_stats(|s| {
        if !is_inbound && scan.unreadable == 0 {
            s.local_bytes = Some(local_bytes);
        }
        s.skipped = skipped;
        s.candidates = candidates.len() as u64;
    });
    if reserved_skipped > 0 {
        ctx.warn(format!(
            "{reserved_skipped} 个文件的目标路径落在 QuantumArk 保留目录 quantumark/ 下，已跳过（该目录不可用于存放备份数据）"
        ));
    }
    ctx.info(format!(
        "需要处理 {} 个文件（未变化 {} 个）",
        candidates.len(),
        skipped
    ));

    // 3. 首次认领（索引为空且远端已有内容时）。
    //    入站任务不做认领：投递队列是瞬态副本，按大小认领后可能把旧版本当成本轮结果，
    //    在「上传后删本地」下就把唯一副本删掉了。
    let first_run = index.is_empty() && !opts.skip_adopt && opts.inbound.is_none();
    let mut replaced: HashSet<String> = HashSet::new();
    if first_run && !candidates.is_empty() {
        ctx.info(
            "索引为空：先读一次云端备份目录，按大小认领文件（只做这一次，之后不再读远端目录）",
        );
        match adopt(ctx, dest.as_ref(), remote_dir, skip_reserved_top).await {
            Ok(remote) => {
                let mut remain = Vec::new();
                for f in candidates.into_iter() {
                    let target = remote_path_of(remote_dir, &f.rel);
                    match remote.get(&f.rel) {
                        Some(entry) if !entry.is_dir && entry.size == f.size => {
                            // 不计算本地 SHA1，按大小认领；同大小但内容不同的文件也会被认领
                            store
                                .upsert_file(&index_row(
                                    job_id, &f.rel, f.size, f.mtime_ns, &target,
                                ))
                                .map_err(RunAbort::Error)?;
                            ctx.with_stats(|s| s.adopted += 1);
                        }
                        Some(_) => {
                            // 远端同名但大小不同
                            replaced.insert(f.rel.clone());
                            remain.push(f);
                        }
                        None => remain.push(f),
                    }
                }
                candidates = remain;
                ctx.info(format!(
                    "认领完成：{} 个文件已在云端，剩余 {} 个需要上传",
                    ctx.stats_snapshot().adopted,
                    candidates.len()
                ));
            }
            Err(DestError::RiskControl(m)) => return Err(RunAbort::RiskControl(m)),
            Err(e) => {
                ctx.warn(format!("首次认领失败（{e}），按全部需要上传处理"));
            }
        }
    }

    // 5. 分批上传：先把一批文件写进各自的临时名（CD2 侧并行排队传输），
    //    再一次性等它们传完并批量改名。115 侧每个文件的固定往返是主要成本，
    //    串行一个等一个的话耗时直接与文件数成正比（实测每文件约 2 秒）。
    let mut dirs = RemoteDirCache::load(store, job_id).map_err(RunAbort::Error)?;
    ensure_dir_cached(ctx, dest.as_ref(), store, &mut dirs, remote_dir).await?;

    let mut streak = 0u32;
    let mut upload_order: Vec<LocalFile> = candidates.clone();
    let mut batch = (policy.upload_batch as usize).clamp(1, 512);

    // 入站（投递队列）模式：过滤半成品/刚写入/仍在隔离的文件，按设备轮询分配预算。
    // 普通镜像任务完全走不到这里，行为不变。
    if let Some(inbound) = &opts.inbound {
        let failures: std::collections::HashMap<String, crate::model::InboundFailureRow> = store
            .load_inbound_failures(job_id)
            .map_err(RunAbort::Error)?
            .into_iter()
            .map(|r| (r.rel.clone(), r))
            .collect();
        let now_s = inbound::now_secs();
        let skipped_by_rule = candidates
            .iter()
            .filter(|f| inbound::skip_reason(f, now_s).is_some())
            .count();
        let (picked, quarantined) = inbound::pick_candidates(&candidates, &failures, now_s);
        if quarantined > 0 {
            ctx.warn(format!(
                "{quarantined} 个文件连续失败已被隔离（内容变化或人工放行后重试）"
            ));
            ctx.with_stats(|s| s.quarantined = quarantined);
        }
        if skipped_by_rule > 0 {
            ctx.info(format!(
                "{skipped_by_rule} 个文件暂不处理（客户端半成品，或刚写入不足 120 秒）"
            ));
        }

        let pressured = ctx.stats_snapshot().pressure;
        if pressured {
            ctx.warn(format!(
                "投递目录剩余空间低于保留值 {}，本轮放宽预算、减小批量，尽快排空队列",
                human(inbound.reserve_bytes)
            ));
        }
        let budget = inbound::effective_budget(inbound, pressured);
        let cursor_key = format!("inbound_cursor_{job_id}");
        let cursor = store
            .get_setting(&cursor_key)
            .map_err(RunAbort::Error)?;
        let plan = inbound::plan_round(&candidates, &picked, budget, cursor.as_deref());
        ctx.with_stats(|s| {
            s.initial_backlog = candidates.len() as u64;
            s.backlog_files = s.initial_backlog;
            s.backlog_bytes = candidates.iter().map(|f| f.size.max(0) as u64).sum();
            s.settling = skipped_by_rule as u64;
        });
        ctx.info(format!(
            "队列：可上传 {} 个文件（{}），本轮安排 {} 个 / {} 台设备{}",
            plan.backlog_files,
            human(plan.backlog_bytes),
            plan.order.len(),
            plan.devices.len(),
            if plan.truncated {
                "，达到本轮预算，剩余设备下轮优先"
            } else {
                ""
            }
        ));
        for device in &plan.devices {
            ctx.info(format!(
                "  设备 {}：{} 个文件（{}）",
                device.name,
                device.files,
                human(device.bytes)
            ));
        }
        upload_order = plan.order.iter().map(|&i| candidates[i].clone()).collect();
        batch = inbound::effective_batch(inbound, policy.upload_batch, pressured) as usize;

        // 本轮的预算/受压状态与游标：无论中途是否中止，都记下来
        match &plan.next_cursor {
            Some(c) => store
                .set_setting(&cursor_key, c)
                .map_err(RunAbort::Error)?,
            None => store
                .delete_setting(&cursor_key)
                .map_err(RunAbort::Error)?,
        }
    }

    // 认领、静置、隔离及预算筛选完成后，分母只包含本轮实际要上传的文件。
    let pending_bytes = upload_order
        .iter()
        .fold(0u64, |sum, f| sum.saturating_add(f.size.max(0) as u64));
    ctx.with_stats(|s| {
        s.pending_initial_files = Some(upload_order.len() as u64);
        s.pending_initial_bytes = Some(pending_bytes);
    });
    let mut chunk: Vec<PendingUpload> = Vec::with_capacity(batch);

    for f in &upload_order {
        ctx.checkpoint()?;
        let dst = remote_path_of(remote_dir, &f.rel);
        let (dir, name) = split_path(&dst);
        if !dirs.contains(&dir) {
            match dest.ensure_dir(&dir).await {
                Ok(()) => dirs.insert(store, &dir).map_err(RunAbort::Error)?,
                Err(DestError::RiskControl(m)) => return Err(RunAbort::RiskControl(m)),
                Err(e) => {
                    streak = register_failure(ctx, &f.rel, &e, streak)?;
                    continue;
                }
            }
        }

        let temp = join_path(&dir, &format!("{name}.bmpart"));
        let pending_id = store.add_pending(job_id, &temp).map_err(RunAbort::Error)?;
        // 入站任务不做认领，索引里不一定有记录，但云端同一路径很可能已经有一份
        // （客户端重推同一个文件）。按「可能已存在」处理，直接走先删旧再改名的常规路径。
        let expect_existing = opts.inbound.is_some()
            || index.contains_key(&f.rel)
            || replaced.contains(&f.rel);
        chunk.push(PendingUpload {
            file: f.clone(),
            dst,
            pending_id,
            expect_existing,
        });

        if chunk.len() >= batch {
            commit_chunk(ctx, dest, store, job_id, opts, &mut chunk, &mut streak).await?;
            // 批次之间留出配置的最小间隔（原来是对每个文件留）
            if policy.file_gap_ms > 0 {
                tokio::time::sleep(Duration::from_millis(policy.file_gap_ms)).await;
            }
        }
    }
    if !chunk.is_empty() {
        commit_chunk(ctx, dest, store, job_id, opts, &mut chunk, &mut streak).await?;
    }

    // 6. 删本地：本次跳过但云端已确认过的文件
    if opts.delete_local {
        if !already_in_cloud.is_empty() {
            ctx.info(format!(
                "清理本地：{} 个文件云端已有确认记录（未变化），按设置删除本地副本",
                already_in_cloud.len()
            ));
            for f in &already_in_cloud {
                ctx.checkpoint()?;
                remove_local(ctx, opts, Path::new(&opts.source), f);
            }
        }
        prune_empty_dirs(ctx, Path::new(&opts.source));
    }

    // 7. 同步删除
    if scan.unreadable > 0 {
        if opts.inbound.is_none() && (opts.sync_delete || !scan.tombstones.is_empty()) {
            ctx.warn("扫描不完整，本轮跳过同步删除和删除标记，保留标记以便下轮复核");
        }
        return Ok(());
    }
    if opts.sync_delete {
        let local: HashSet<&str> = scan.files.iter().map(|f| f.rel.as_str()).collect();
        let mut gone: Vec<FileRow> = index
            .values()
            .filter(|r| !local.contains(r.rel.as_str()))
            .filter(|r| indexed_target(r, remote_dir, dest_root.as_deref()))
            .cloned()
            .collect();
        gone.sort_by(|a, b| a.rel.cmp(&b.rel));
        if gone.is_empty() {
            ctx.info("同步删除：没有需要在云端删除的文件");
        } else {
            ctx.info(format!("同步删除：{} 个文件在源端已不存在", gone.len()));
            for row in gone {
                ctx.checkpoint()?;
                match dest.delete(&row.remote_path).await {
                    Ok(()) | Err(DestError::NotFound(_)) => {
                        store
                            .delete_file_row(job_id, &row.rel)
                            .map_err(RunAbort::Error)?;
                        ctx.with_stats(|s| s.deleted += 1);
                        ctx.info(format!("已从云端删除 {}", row.remote_path));
                    }
                    Err(DestError::RiskControl(m)) => return Err(RunAbort::RiskControl(m)),
                    Err(e) => {
                        streak = register_failure(ctx, &row.rel, &e, streak)?;
                    }
                }
                tokio::time::sleep(Duration::from_millis(policy.delete_gap_ms)).await;
            }
        }
    }

    // 8. 处理客户端写的删除标记（本地删除 → 云端删除）。
    //    入站任务在前面的候选计算之前已经处理过（见 `apply_inbound_tombstones`），
    //    这里只保留普通镜像任务的原有行为，一行不改。
    if opts.inbound.is_none() {
        process_tombstones(
            ctx,
            dest.as_ref(),
            store,
            job_id,
            remote_dir,
            &scan.tombstones,
        )
        .await?;
    }

    Ok(())
}

/// 没有增量文件也要消费容量快照。每台设备只写一次，时间以 NAS 为准。
fn consume_capacity_reports(
    ctx: &RunCtx,
    store: &Store,
    job_id: i64,
    root: &Path,
    reports: &[inbound::CapacityReport],
) -> Result<(), RunAbort> {
    let mut groups = std::collections::BTreeMap::new();
    for report in reports {
        groups.entry(&report.device).or_insert_with(Vec::new).push(report);
    }
    let base = root.canonicalize().ok();
    for (device, reports) in groups {
        ctx.checkpoint()?;
        let latest = reports.iter().max_by_key(|r| (r.marker.mtime_ns, r.stamp)).unwrap();
        if let Err(e) = store.save_device_capacity(
            job_id, device, latest.bytes, latest.files, latest.marker.mtime_ns,
        ) {
            ctx.warn(format!("{device}: {e}，下轮重试"));
            continue;
        }
        for report in reports {
            let file = &report.marker;
            let path = Path::new(&file.abs);
            if local_still_matches(file)
                && let (Some(base), Ok(real)) = (&base, path.canonicalize())
                && real == base.join(&file.rel)
                && let Err(e) = std::fs::remove_file(real)
            {
                ctx.warn(format!("{device}: 清理容量标记失败：{e}"));
            }
        }
    }
    Ok(())
}

pub(crate) fn same_version(row: &FileRow, file: &LocalFile, expected: &str) -> bool {
    row.size == file.size && row.mtime_ns == file.mtime_ns && row.remote_path == expected
}

/// 运行和预览都只信任属于当前目录、相对路径完全一致的索引行。
pub(crate) fn indexed_target(row: &FileRow, remote_dir: &str, root: Option<&str>) -> bool {
    is_safe_rel(&row.rel)
        && row.remote_path == remote_path_of(remote_dir, &row.rel)
        && !root.is_some_and(|r| crate::manifest::is_reserved_path(r, &row.remote_path))
}

/// 兼容旧版单路径标记。路径合法性和删除授权由调用方单独复核。
pub(crate) fn marker_rels(text: &str) -> Option<Vec<String>> {
    match serde_json::from_str::<serde_json::Value>(text).ok()? {
        serde_json::Value::Array(items) => Some(
            items
                .into_iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        ),
        serde_json::Value::String(s) => Some(vec![s]),
        _ => None,
    }
}

/// 删除本地文件前复核：扫描之后这个文件没有被写端替换过。
///
/// “上传后删除本地”常配合投递目录（SMB 中转）：客户端可能在“扫描 → 上传 → 删本地”
/// 之间把新版本 rename 到位。这时删掉会把新版本丢掉，而索引记录的还是旧版本，
/// 客户端清单又认为已发送，云端就停在旧内容上。所以删除前必须再 stat 一次。
fn local_still_matches(f: &LocalFile) -> bool {
    match std::fs::symlink_metadata(&f.abs) {
        Ok(meta) => {
            meta.is_file() && meta.len() as i64 == f.size && super::mtime_ns(&meta) == f.mtime_ns
        }
        Err(_) => false,
    }
}

/// 删除（或移到回收目录）一个已确认在云端的本地文件。
fn remove_local(ctx: &RunCtx, opts: &MirrorOptions, root: &Path, f: &LocalFile) {
    if !local_still_matches(f) {
        ctx.warn(format!(
            "{}: 扫描后已被修改或已不存在，保留本地文件，下一轮再处理",
            f.rel
        ));
        return;
    }
    let path = Path::new(&f.abs);
    let root_real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let file_real = match path.canonicalize() {
        Ok(p) => p,
        Err(e) => {
            ctx.warn(format!("{}: 取真实路径失败，跳过删除（{e}）", f.rel));
            return;
        }
    };
    if !file_real.starts_with(&root_real) || file_real == root_real {
        ctx.warn(format!("{}: 不在源目录内，跳过删除", f.rel));
        return;
    }

    let trash = opts
        .local_trash
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match trash {
        Some(trash_root) => {
            let target = Path::new(trash_root).join(&f.rel);
            if let Some(dir) = target.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            match std::fs::rename(&file_real, &target) {
                Ok(()) => {
                    ctx.with_stats(|s| s.local_deleted += 1);
                    ctx.info(format!("已移到回收目录 {} → {}", f.rel, target.display()));
                }
                Err(e) => ctx.warn(format!(
                    "{}: 移到回收目录失败（可能不在同一文件系统），保留本地文件：{e}",
                    f.rel
                )),
            }
        }
        None => match std::fs::remove_file(&file_real) {
            Ok(()) => {
                ctx.with_stats(|s| s.local_deleted += 1);
                ctx.info(format!("已删除本地文件 {}", f.rel));
            }
            Err(e) => ctx.warn(format!("{}: 删除本地文件失败：{e}", f.rel)),
        },
    }
}

/// 处理客户端写入的删除标记：只删除索引里记录过、且位于本任务远端目录下的路径。
///
/// 标记文件由客户端生成（JSON 数组，路径相对标记文件所在目录）。处理成功的标记
/// 会被删掉；有失败项则保留，下一轮只重试未完成的请求。
/// 入站任务的删除：先把标记里的路径写成账本行，再按账本执行，最后才删标记文件。
///
/// 与 `process_tombstones` 的区别（普通镜像任务继续用那个）：
///   - 请求先落库，执行时必须仍出现在本轮读取的标记中；
///   - **本地本轮仍存在的路径不删**：客户端可能已经重新放回了新版本；
///   - 仅已确认设备在自己目录下的请求可自动执行，其余请求等待逐条审批。
///
/// 返回本轮实际删掉的 `rel` 集合，供候选计算把同名文件让开一轮。
async fn apply_inbound_tombstones(
    ctx: &RunCtx,
    dest: &dyn Destination,
    store: &Store,
    job_id: i64,
    remote_dir: &str,
    tombstones: &[(PathBuf, String)],
    local_rels: &HashSet<&str>,
) -> Result<HashSet<String>, RunAbort> {
    use crate::model::tombstone_status as ts;

    let mut removed: HashSet<String> = HashSet::new();
    if tombstones.is_empty() {
        return Ok(removed);
    }

    // 只有「已确认」的设备才获得删除权。自动登记只说明见过这个目录名，
    // 不能据此让任何能写共享的人删掉别人的云端数据。
    let trusted_devices: HashSet<String> = store
        .list_inbound_devices(job_id)
        .map_err(RunAbort::Error)?
        .into_iter()
        .filter(|d| d.trusted)
        .map(|d| d.name)
        .collect();
    let index: HashMap<String, FileRow> = store
        .load_files(job_id)
        .map_err(RunAbort::Error)?
        .into_iter()
        .map(|r| (r.rel.clone(), r))
        .collect();
    let root = super::destination_root(store, job_id);
    let policy = ctx.policy().clone();
    let mut streak = 0u32;

    // 仅处理本轮成功读取且仍在标记中的请求。客户端可能撤回或替换标记。
    let mut snapshots = HashMap::new();
    let mut current = HashSet::new();
    // 1) 先把标记里能读到的路径写进账本（不碰云端）
    for (path, rel_dir) in tombstones {
        let marker = path.to_string_lossy().to_string();
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                ctx.warn(format!("读取删除标记 {marker} 失败：{e}"));
                continue;
            }
        };
        let Some(rels) = marker_rels(&text) else {
            ctx.warn(format!("删除标记格式不对，跳过：{marker}"));
            continue;
        };

        for rel in rels {
            let rel = rel.trim();
            if rel.is_empty() {
                continue;
            }
            if !is_safe_rel(rel) {
                ctx.warn(format!("删除标记里的路径不合法，跳过：{rel}"));
                continue;
            }
            let full_rel = if rel_dir.is_empty() {
                rel.to_string()
            } else {
                format!("{rel_dir}/{rel}")
            };
            let device = super::inbound::device_key(&full_rel);
            // 标记所在目录的首段（空 = 标记放在源目录根上）
            let marker_device = rel_dir
                .split('/')
                .next()
                .unwrap_or_default()
                .trim()
                .to_string();
            let (status, reason) = if marker_device.is_empty() {
                // 根目录的标记可以指向任何设备，等于跨设备授权删除：一律人工确认。
                (ts::PENDING_CONFIRM, Some("删除标记放在源目录根上，需人工确认"))
            } else if device != marker_device {
                // 硬规则：一台设备的标记只能删它自己目录下的路径。
                // 这是防止「能写共享的人删掉别人数据」的那道线。
                (
                    ts::PENDING_CONFIRM,
                    Some("删除标记指向了其它设备的目录，越权（默认拒绝，需人工确认才执行）"),
                )
            } else if !trusted_devices.contains(&device) {
                (ts::PENDING_CONFIRM, Some("该设备尚未确认，删除请求需人工确认"))
            } else {
                (ts::PENDING, None)
            };
            let id = store
                .ingest_tombstone(
                    job_id,
                    &marker,
                    &full_rel,
                    (!device.is_empty()).then_some(device.as_str()),
                    "marker",
                    status,
                    reason,
                )
                .map_err(RunAbort::Error)?;
            current.insert(id);
        }
        snapshots.insert(marker, (path, text));
    }

    // 2) 按账本执行：只删「索引里有 + 在任务目录下 + 本地本轮已不存在」的
    let open = store.list_open_tombstones(job_id).map_err(RunAbort::Error)?;
    let mut marker_failed: HashSet<String> = HashSet::new();
    for row in open {
        if !current.contains(&row.id) {
            // 只在成功读取同一标记后关闭撤回的条目，读取失败时保留原状态。
            if snapshots.contains_key(&row.marker_path) {
                store
                    .mark_tombstone(row.id, ts::SKIPPED, Some("当前标记已不包含该请求"))
                    .map_err(RunAbort::Error)?;
            }
            continue;
        }
        if row.status != ts::PENDING && row.status != ts::FAILED {
            continue;
        }
        ctx.checkpoint()?;
        let Some(index_row) = index.get(&row.rel) else {
            // 从没上传过、或已经删过：账本直接关掉
            store
                .mark_tombstone(row.id, ts::SKIPPED, Some("索引里没有这个路径"))
                .map_err(RunAbort::Error)?;
            continue;
        };
        if transfer_path(&row.rel) {
            store
                .mark_tombstone(row.id, ts::SKIPPED, Some("转存批次不接受同步删除"))
                .map_err(RunAbort::Error)?;
            continue;
        }
        if local_rels.contains(row.rel.as_str()) {
            store
                .mark_tombstone(
                    row.id,
                    ts::SKIPPED,
                    Some("本地本轮仍存在（可能是重新放回的新版本），这次不删"),
                )
                .map_err(RunAbort::Error)?;
            continue;
        }
        if !indexed_target(index_row, remote_dir, root.as_deref()) {
            store
                .mark_tombstone(row.id, ts::SKIPPED, Some("索引路径不匹配或位于保留目录"))
                .map_err(RunAbort::Error)?;
            continue;
        }
        match dest.delete(&index_row.remote_path).await {
            Ok(()) | Err(DestError::NotFound(_)) => {
                store
                    .delete_file_row(job_id, &row.rel)
                    .map_err(RunAbort::Error)?;
                store
                    .mark_tombstone(row.id, ts::DELETED, None)
                    .map_err(RunAbort::Error)?;
                removed.insert(row.rel.clone());
                ctx.with_stats(|s| s.deleted += 1);
                ctx.info(format!("按删除标记移除云端 {}", index_row.remote_path));
            }
            Err(DestError::RiskControl(m)) => {
                // 风控要整轮停下；先记下失败，下一轮继续
                store
                    .mark_tombstone(row.id, ts::FAILED, Some(m.as_str()))
                    .map_err(RunAbort::Error)?;
                return Err(RunAbort::RiskControl(m));
            }
            Err(e) => {
                store
                    .mark_tombstone(row.id, ts::FAILED, Some(e.message()))
                    .map_err(RunAbort::Error)?;
                marker_failed.insert(row.marker_path.clone());
                streak = register_failure(ctx, &row.rel, &e, streak)?;
            }
        }
        tokio::time::sleep(Duration::from_millis(policy.delete_gap_ms)).await;
    }

    // 3) 标记里没有未终态请求了才删标记文件；有失败就留着，下轮重试
    for (marker, (path, text)) in snapshots {
        if marker_failed.contains(&marker) {
            ctx.warn(format!("删除标记 {marker} 还有失败项，保留到下一轮"));
            continue;
        }
        let open = store
            .open_tombstone_count_of_marker(job_id, &marker)
            .map_err(RunAbort::Error)?;
        if open > 0 {
            // 还有待人工确认的条目：标记留着，等人处理
            continue;
        }
        // 客户端可能在上传期间追加了新路径，留到下轮处理。
        if std::fs::read_to_string(path).ok().as_ref() != Some(&text) {
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => store
                .consume_marker(job_id, &marker)
                .map_err(RunAbort::Error)?,
            Err(e) => ctx.warn(format!("删除标记 {marker} 处理完但删不掉：{e}")),
        }
    }

    Ok(removed)
}

async fn process_tombstones(
    ctx: &RunCtx,
    dest: &dyn Destination,
    store: &Store,
    job_id: i64,
    remote_dir: &str,
    tombstones: &[(PathBuf, String)],
) -> Result<(), RunAbort> {
    // 开放接口创建的普通镜像只做备份，不接受源目录里的云端删除指令。
    if tombstones.is_empty() || store.api_grant(job_id).map_err(RunAbort::Error)?.is_some() {
        return Ok(());
    }
    // 上传阶段可能刚写过索引，重新读一次，避免漏掉本轮刚上传的文件
    let index: HashMap<String, FileRow> = store
        .load_files(job_id)
        .map_err(RunAbort::Error)?
        .into_iter()
        .map(|r| (r.rel.clone(), r))
        .collect();
    let policy = ctx.policy().clone();
    let root = super::destination_root(store, job_id);
    let mut streak = 0u32;

    for (path, rel_dir) in tombstones {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                ctx.warn(format!("读取删除标记 {} 失败：{e}", path.display()));
                continue;
            }
        };
        let Some(rels) = marker_rels(&text) else {
            ctx.warn(format!("删除标记格式不对，跳过：{}", path.display()));
            continue;
        };

        let mut failed = false;
        for rel in rels {
            let rel = rel.trim();
            if rel.is_empty() {
                continue;
            }
            if !is_safe_rel(rel) {
                ctx.warn(format!("删除标记里的路径不合法，跳过：{rel}"));
                continue;
            }
            let full_rel = if rel_dir.is_empty() {
                rel.to_string()
            } else {
                format!("{rel_dir}/{rel}")
            };
            let Some(row) = index.get(&full_rel) else {
                // 索引里没有：从没上传过，或已经被删过，没什么可做
                continue;
            };
            if !indexed_target(row, remote_dir, root.as_deref()) {
                ctx.warn(format!(
                    "{}: 索引路径不匹配或位于保留目录，跳过删除",
                    row.remote_path
                ));
                continue;
            }
            ctx.checkpoint()?;
            match dest.delete(&row.remote_path).await {
                Ok(()) | Err(DestError::NotFound(_)) => {
                    store
                        .delete_file_row(job_id, &full_rel)
                        .map_err(RunAbort::Error)?;
                    ctx.with_stats(|s| s.deleted += 1);
                    ctx.info(format!("按删除标记移除云端 {}", row.remote_path));
                }
                Err(e) => {
                    failed = true;
                    streak = register_failure(ctx, &full_rel, &e, streak)?;
                }
            }
            tokio::time::sleep(Duration::from_millis(policy.delete_gap_ms)).await;
        }

        if failed {
            ctx.warn(format!(
                "删除标记 {} 还有失败项，保留到下一轮",
                path.display()
            ));
        } else {
            match std::fs::remove_file(path) {
                Ok(()) => ctx.info(format!("已处理删除标记 {}", path.display())),
                Err(e) => ctx.warn(format!("删除标记 {} 处理完但删不掉：{e}", path.display())),
            }
        }
    }
    Ok(())
}

/// 标记里的路径必须是相对路径，且不能跳出所在目录。
pub(crate) fn is_safe_rel(rel: &str) -> bool {
    if rel.starts_with('/') || rel.contains('\\') {
        return false;
    }
    rel.split('/')
        .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// 清理源目录里变空的子目录（不动源目录本身）。
fn prune_empty_dirs(ctx: &RunCtx, root: &Path) {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(entry.path());
            }
        }
        if dir != root {
            dirs.push(dir);
        }
    }
    // 深度优先：先删最深的
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    let mut removed = 0usize;
    for dir in dirs {
        let empty = std::fs::read_dir(&dir)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
        if empty && std::fs::remove_dir(&dir).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        ctx.info(format!("清理了 {removed} 个空目录"));
    }
}

pub(crate) fn compile(patterns: &[String]) -> Result<GlobSet, String> {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        let glob = Glob::new(p).map_err(|e| format!("规则 {p} 不合法: {e}"))?;
        b.add(glob);
    }
    b.build().map_err(|e| format!("规则集构建失败: {e}"))
}

/// 一次性读取远端备份目录，返回 rel -> 远端项。
async fn adopt(
    ctx: &RunCtx,
    dest: &dyn Destination,
    remote_dir: &str,
    skip_reserved_top: bool,
) -> Result<HashMap<String, RemoteEntry>, DestError> {
    let mut out = HashMap::new();
    if dest.stat(remote_dir).await?.is_none() {
        ctx.info(format!("云端备份目录 {remote_dir} 还不存在，无需认领"));
        return Ok(out);
    }
    let mut stack = vec![(remote_dir.to_string(), String::new())];
    let mut dirs = 0u32;
    while let Some((dir, prefix)) = stack.pop() {
        if ctx.is_cancelled() {
            break;
        }
        let entries = match dest.list_dir(&dir).await {
            Ok(e) => e,
            Err(DestError::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        dirs += 1;
        for e in entries {
            if prefix.is_empty()
                && skip_reserved_top
                && e.is_dir
                && e.name == crate::manifest::RESERVED_DIR_NAME
            {
                ctx.info("已跳过 QuantumArk 保留目录 quantumark/（不参与认领）");
                continue;
            }
            let rel = if prefix.is_empty() {
                e.name.clone()
            } else {
                format!("{prefix}/{}", e.name)
            };
            if e.is_dir {
                stack.push((join_path(&dir, &e.name), rel));
            } else {
                out.insert(rel, e);
            }
        }
        if dirs.is_multiple_of(20) {
            ctx.info(format!("已读取 {dirs} 个远端目录（限速中）"));
        }
        if dirs > 5000 {
            ctx.warn("远端目录超过 5000 个，停止继续认领，其余按需要上传处理");
            break;
        }
        tokio::time::sleep(Duration::from_millis(ctx.policy().list_gap_ms)).await;
    }
    ctx.info(format!("远端读取完成：{dirs} 个目录、{} 个文件", out.len()));
    Ok(out)
}

/// 已写入临时名、等待结算的一次上传。
struct PendingUpload {
    file: LocalFile,
    dst: String,
    pending_id: i64,
    expect_existing: bool,
}

// 转存批次用独立路径，普通增量文件不增加计算和查询开销。
fn transfer_path(rel: &str) -> bool {
    let mut parts = rel.split('/');
    parts.next();
    parts
        .next()
        .and_then(|v| v.strip_prefix("转存-"))
        .is_some_and(|id| id.len() == 20 && id.bytes().all(|v| v.is_ascii_hexdigit()))
        && parts
            .next()
            .is_some_and(|batch| batch.len() == 32 && batch.bytes().all(|v| v.is_ascii_hexdigit()))
        && parts.next().is_some()
}

// 计算实际送给 CD2 的字节摘要，不重读可能已被替换的中转文件。
struct TransferReader {
    file: tokio::fs::File,
    digest: Arc<std::sync::Mutex<Sha1>>,
}

impl AsyncRead for TransferReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let start = buf.filled().len();
        let result = std::pin::Pin::new(&mut self.file).poll_read(cx, buf);
        if buf.filled().len() > start {
            self.digest.lock().unwrap().update(&buf.filled()[start..]);
        }
        result
    }
}

async fn verify_transfer(
    dest: &dyn Destination,
    dst: &str,
    size: u64,
    digest: &str,
) -> Result<(), DestError> {
    if let Some(entry) = dest.stat(dst).await?
        && !entry.is_dir
        && entry.name == split_path(dst).1
        && entry.size == size as i64
        && entry
            .sha1
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_none_or(|s| s.eq_ignore_ascii_case(digest))
    {
        return Ok(());
    }
    Err(DestError::Transient(
        "转存正式文件尚未通过核对，保留源文件".into(),
    ))
}

/// 阶段一：打开本地文件写进临时名，不等 CD2 传到 115。
async fn stage_one(
    ctx: &RunCtx,
    dest: &dyn Destination,
    f: &LocalFile,
    dst: &str,
    expect_existing: bool,
    digest: Option<Arc<std::sync::Mutex<Sha1>>>,
) -> Result<StagedUpload, DestError> {
    let total = f.size.max(0) as u64;
    ctx.info(format!(
        "开始上传 {}（{}，{}）",
        f.rel,
        human(total),
        if expect_existing {
            "覆盖旧版本"
        } else {
            "新增"
        }
    ));
    let file = tokio::fs::File::open(&f.abs)
        .await
        .map_err(|e| DestError::Other(format!("打开 {} 失败: {e}", f.abs)))?;
    let progress = ctx.file_counter(&f.rel, total);
    let cancel = ctx.cancel_flag();

    let ticker = {
        let ctx = ctx.clone();
        let progress = progress.clone();
        let rel = f.rel.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                if ctx.is_cancelled() {
                    return;
                }
                let sent = progress.load(Ordering::Relaxed);
                ctx.info(format!("{rel}: 已发送 {} / {}", human(sent), human(total)));
            }
        })
    };

    let result = dest
        .stage_upload(UploadRequest {
            dst_path: dst,
            reader: match digest {
                Some(digest) => Box::new(TransferReader { file, digest }),
                None => Box::new(file),
            },
            expected_len: Some(total),
            expect_existing,
            progress,
            cancel,
            // 批量路径下不要求 CD2 立刻上传，交给 CD2 自己的并发上限限流
            immediate: false,
        })
        .await;
    ticker.abort();
    result
}

/// 阶段一 + 阶段二：一批文件并发写入临时名，再一次性结算（等传完、核对大小、批量改名）。
///
/// 并发写入是关键：CD2 的建文件/写入/改名都是几毫秒级的调用，真正的耗时在
/// 115 侧排队（CD2 的 `maxProcessTasks`）。串行写只会让 CD2 的并发槽空转。
async fn commit_chunk(
    ctx: &RunCtx,
    dest: &Arc<dyn Destination>,
    store: &Store,
    job_id: i64,
    opts: &MirrorOptions,
    chunk: &mut Vec<PendingUpload>,
    streak: &mut u32,
) -> Result<(), RunAbort> {
    let items = std::mem::take(chunk);
    if items.is_empty() {
        return Ok(());
    }

    // ---- 阶段一：并发写进各自的临时名 ----
    // 写完后立刻复核源文件是否还是扫描时的样子。客户端可能在我们读完到正式名出现
    // 之间换上新版本：此时发上去的是旧内容，而本地那份唯一副本会被「上传后删本地」
    // 删掉。发现不一致就回滚临时名，留到下一轮，不算失败、不进隔离。
    let mut set = tokio::task::JoinSet::new();
    let digests: Vec<_> = items
        .iter()
        .map(|item| {
            (opts.inbound.is_some() && transfer_path(&item.file.rel))
                .then(|| Arc::new(std::sync::Mutex::new(Sha1::new())))
        })
        .collect();
    for (idx, item) in items.iter().enumerate() {
        let digest = digests[idx].clone();
        let dest = dest.clone();
        let ctx = ctx.clone();
        let file = item.file.clone();
        let dst = item.dst.clone();
        let expect_existing = item.expect_existing;
        set.spawn(async move {
            let res = stage_one(&ctx, dest.as_ref(), &file, &dst, expect_existing, digest).await;
            let deferred = match &res {
                Ok(staged) if !staged.temp_path.is_empty() && !local_still_matches(&file) => {
                    let _ = dest.delete(&staged.temp_path).await;
                    true
                }
                _ => false,
            };
            (idx, res, deferred)
        });
    }

    let mut results: Vec<Option<Result<StagedUpload, DestError>>> = vec![None; items.len()];
    let mut deferred: Vec<usize> = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((idx, res, was_deferred)) => {
                if was_deferred {
                    deferred.push(idx);
                    results[idx] = None;
                } else {
                    results[idx] = Some(res);
                }
            }
            Err(e) => return Err(RunAbort::Error(format!("上传任务异常退出: {e}"))),
        }
    }

    // 被推迟的文件：清掉 pending 行、记一笔统计，下一轮重新比对上传。
    for idx in deferred {
        let item = &items[idx];
        store.remove_pending(item.pending_id).ok();
        ctx.with_stats(|s| s.deferred += 1);
        ctx.info(format!(
            "{}: 上传途中源文件已变化，本轮不发布，下一轮重试",
            item.file.rel
        ));
    }

    // ---- 阶段二：结算这一批 ----
    let mut ready: Vec<(usize, StagedUpload)> = Vec::new();
    for (idx, res) in results.into_iter().enumerate() {
        match res {
            Some(Ok(s)) => ready.push((idx, s)),
            Some(Err(e)) => {
                let item = &items[idx];
                store.remove_pending(item.pending_id).ok();
                note_failure(store, job_id, opts, item, &e, ctx);
                *streak = register_failure(ctx, &item.file.rel, &e, *streak)?;
            }
            // 被推迟的项：已经处理过，不参与本轮结算
            None => {}
        }
    }
    if ready.is_empty() {
        return Ok(());
    }

    let staged: Vec<StagedUpload> = ready.iter().map(|(_, s)| s.clone()).collect();
    let outcomes = dest
        .commit_uploads(staged, &ctx.cancel_flag())
        .await
        .map_err(|e| RunAbort::RiskControl(e.message().to_string()))?;

    for ((idx, _), outcome) in ready.into_iter().zip(outcomes) {
        let item = &items[idx];
        let digest = digests[idx]
            .as_ref()
            .map(|h| hex::encode(h.lock().unwrap().clone().finalize()));
        let outcome = match (outcome, &digest) {
            (Ok(out), Some(hash)) => {
                ctx.checkpoint()?;
                verify_transfer(dest.as_ref(), &item.dst, out.size as u64, hash)
                    .await
                    .map(|()| out)
            }
            (other, _) => other,
        };
        match outcome {
            Ok(out) => {
                store.remove_pending(item.pending_id).ok();
                let mut row = index_row(
                    job_id,
                    &item.file.rel,
                    out.size,
                    item.file.mtime_ns,
                    &item.dst,
                );
                row.sha1 = digest;
                store.upsert_file(&row).map_err(RunAbort::Error)?;
                ctx.with_stats(|s| {
                    if opts.inbound.is_some() {
                        s.backlog_files = s.backlog_files.saturating_sub(1);
                        s.backlog_bytes = s.backlog_bytes.saturating_sub(item.file.size.max(0) as u64);
                    }
                    s.uploaded += 1;
                    s.uploaded_bytes += out.size.max(0) as u64;
                });
                ctx.info(format!(
                    "已上传 {}（{}）",
                    item.file.rel,
                    human(out.size.max(0) as u64)
                ));
                if opts.delete_local {
                    remove_local(ctx, opts, Path::new(&opts.source), &item.file);
                }
                // 成功就把这个文件的失败记录清掉（含隔离状态）
                if opts.inbound.is_some() {
                    let _ = store.clear_inbound_failure(job_id, &item.file.rel);
                    if let Some(device) = crate::model::device_of(&item.file.rel) {
                        if let Err(e) = store.note_device_success(job_id, device) {
                            ctx.warn(e);
                        }
                    }
                }
                *streak = 0;
            }
            Err(e) => {
                store.remove_pending(item.pending_id).ok();
                note_failure(store, job_id, opts, item, &e, ctx);
                *streak = register_failure(ctx, &item.file.rel, &e, *streak)?;
            }
        }
    }
    Ok(())
}

/// 记一次单文件失败（只在入站任务上落库），返回是否已进入隔离。
///
/// 与 `register_failure` 分工：后者管整轮的连续失败计数与中止，这里管「这个文件」
/// 跨轮的失败次数，用来跳过反复失败的文件、不让它每轮白吃配额。
fn note_failure(
    store: &Store,
    job_id: i64,
    opts: &MirrorOptions,
    item: &PendingUpload,
    err: &DestError,
    ctx: &RunCtx,
) {
    let Some(inbound) = &opts.inbound else {
        return;
    };
    match store.record_inbound_failure(
        job_id,
        &item.file.rel,
        ctx.run_id(),
        item.file.size,
        item.file.mtime_ns,
        err.message(),
        inbound.isolate_threshold(),
    ) {
        Ok(true) => ctx.warn(format!(
            "{}: 已连续失败 {} 轮，暂停重试（文件内容变化或人工放行后继续）",
            item.file.rel,
            inbound.isolate_threshold()
        )),
        Ok(false) => {}
        Err(e) => ctx.warn(format!("记录失败状态出错（不影响本次运行）: {e}")),
    }
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::fake::{FakeDest, fast_policy, test_ctx};
    use crate::model::MirrorOptions;
    use crate::store::Store;

    fn sample_source() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"aaa").unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/b.txt"), b"bbb").unwrap();
        std::fs::create_dir_all(dir.path().join("@eaDir")).unwrap();
        std::fs::write(dir.path().join("@eaDir/thumb.jpg"), b"x").unwrap();
        dir
    }

    fn opts(source: &str) -> MirrorOptions {
        MirrorOptions {
            source: source.to_string(),
            include: vec![],
            exclude: vec!["@eaDir".to_string()],
            sync_delete: false,
            skip_adopt: false,
            delete_local: false,
            local_trash: None,
            inbound: None,
        }
    }

    /// 把 Arc<FakeDest> 当成 Arc<dyn Destination> 传给 run()。
    fn as_dyn(d: &std::sync::Arc<FakeDest>) -> std::sync::Arc<dyn Destination> {
        d.clone()
    }

    async fn test_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        (dir, store)
    }

    /// 建一个带真实目的地（root=/115open/backup）的任务，返回 (store, job_id)。
    async fn store_with_root_job(remote_dir: &str) -> (tempfile::TempDir, Store, i64) {
        let (sd, store) = test_store().await;
        let dest_id = store
            .insert_destination(
                "测试目的地",
                "clouddrive2",
                r#"{"address":"http://127.0.0.1:19798","root":"/115open/backup"}"#,
                None,
            )
            .unwrap();
        let job_id = store
            .insert_job("保留目录测试", true, "mirror", dest_id, remote_dir, None, None, "{}", None)
            .unwrap();
        (sd, store, job_id)
    }

    #[tokio::test]
    async fn 保留目录不进认领不下载不删除且本地同路径被跳过() {
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), b"aaa").unwrap();
        std::fs::create_dir_all(src.path().join("quantumark/config")).unwrap();
        std::fs::write(
            src.path().join("quantumark/config/quantumark-manifest.json"),
            b"{}",
        )
        .unwrap();

        let (_sd, store, job_id) = store_with_root_job("/115open/backup").await;
        let dest = std::sync::Arc::new(FakeDest::new());
        dest.put("/115open/backup/quantumark/config/quantumark-manifest.json", b"{}");
        dest.put("/115open/backup/a.txt", b"aaa");
        // 索引里被污染一行指向保留目录：同步删除不得删它
        store
            .upsert_file(&index_row(
                job_id,
                "quantumark/config/quantumark-manifest.json",
                2,
                1,
                "/115open/backup/quantumark/config/quantumark-manifest.json",
            ))
            .unwrap();
        let o = opts(src.path().to_str().unwrap());

        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, job_id, "/115open/backup", &o)
            .await
            .unwrap();
        // 首次认领不会把保留清单写成 a.txt 的认领；本地 quantumark 路径被跳过，不覆盖云端清单
        assert!(dest.exists("/115open/backup/quantumark/config/quantumark-manifest.json"));
        assert_eq!(
            dest.content("/115open/backup/quantumark/config/quantumark-manifest.json")
                .as_deref(),
            Some(&b"{}"[..])
        );
        // 远端 a.txt 同大小（3 字节）被认领，不重传
        assert_eq!(dest.upload_count(), 0);
    }

    #[tokio::test]
    async fn 同步删除与删除标记不碰保留目录() {
        let src = tempfile::tempdir().unwrap();
        let (_sd, store, job_id) = store_with_root_job("/115open/backup").await;
        let dest = std::sync::Arc::new(FakeDest::new());
        dest.put("/115open/backup/quantumark/manifest.json", b"keep");
        store
            .upsert_file(&index_row(
                job_id,
                "quantumark/manifest.json",
                4,
                1,
                "/115open/backup/quantumark/manifest.json",
            ))
            .unwrap();
        let mut o = opts(src.path().to_str().unwrap());
        o.sync_delete = true;
        // 源目录为空 → 空目录保护直接返回；放一个无关文件走完流程
        std::fs::write(src.path().join("a.txt"), b"aaa").unwrap();
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, job_id, "/115open/backup", &o)
            .await
            .unwrap();
        assert!(dest.exists("/115open/backup/quantumark/manifest.json"), "保留目录不应被同步删除");
    }

    #[tokio::test]
    async fn 历史任务的远端目录在保留目录内时整体跳过() {
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), b"aaa").unwrap();
        let (_sd, store, job_id) = store_with_root_job("/115open/backup/quantumark/config").await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = opts(src.path().to_str().unwrap());
        let (ctx, _log) = test_ctx(fast_policy());
        run(
            &ctx,
            &(as_dyn(&dest)),
            &store,
            job_id,
            "/115open/backup/quantumark/config",
            &o,
        )
        .await
        .unwrap();
        assert_eq!(dest.upload_count(), 0);
        assert_eq!(dest.list_count(), 0);
    }

    #[tokio::test]
    async fn 首次全部上传_二次不再重传也不读远端() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = opts(src.path().to_str().unwrap());

        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert_eq!(dest.upload_count(), 2, "两个文件（@eaDir 被排除）");
        assert_eq!(ctx.stats_snapshot().pending_initial_files, Some(2));
        assert_eq!(ctx.stats_snapshot().pending_initial_bytes, Some(6));
        assert!(dest.exists("/115open/backup/a.txt"));
        assert!(dest.exists("/115open/backup/sub/b.txt"));
        assert!(!dest.exists("/115open/backup/@eaDir/thumb.jpg"));
        let lists = dest.list_count();

        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert_eq!(dest.upload_count(), 2, "未变化不应重传");
        assert_eq!(dest.list_count(), lists, "二次运行不应再列远端目录");
        assert_eq!(ctx2.stats_snapshot().skipped, 2);
        assert_eq!(ctx2.stats_snapshot().local_bytes, Some(6), "包含未变化文件，排除 @eaDir");
    }

    #[tokio::test]
    async fn 首次运行认领内容一致的远端文件() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        dest.put("/115open/backup/a.txt", b"aaa");
        let o = opts(src.path().to_str().unwrap());

        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        let stats = ctx.stats_snapshot();
        assert_eq!(stats.adopted, 1);
        assert_eq!(dest.upload_count(), 1, "只传没认领的那个");
    }

    #[tokio::test]
    async fn 文件改过会重新上传() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = opts(src.path().to_str().unwrap());

        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert_eq!(dest.upload_count(), 2);

        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::write(src.path().join("a.txt"), b"aaa-changed").unwrap();
        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert_eq!(dest.upload_count(), 3);
        assert_eq!(
            dest.content("/115open/backup/a.txt"),
            Some(b"aaa-changed".to_vec())
        );
    }

    #[tokio::test]
    async fn 批量上传一轮写完再结算_旧版本在新版本就位后才换掉() {
        // 批次大小取 1 时等价于原来的串行路径，取大值时走批量路径。
        // 两种取消/失败语义都要保持一致：正式名只在结算成功后才出现。
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = opts(src.path().to_str().unwrap());

        let mut policy = fast_policy();
        policy.upload_batch = 64;
        let (ctx, _log) = test_ctx(policy.clone());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert_eq!(dest.upload_count(), 2);
        assert!(dest.exists("/115open/backup/a.txt"));
        assert!(
            !dest.exists("/115open/backup/a.txt.bmpart"),
            "结算后不应留下临时文件"
        );

        // 改内容重传：新版本校验通过后才换成正式名，旧版本不会先消失
        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::write(src.path().join("a.txt"), b"version-2-longer").unwrap();
        let (ctx2, _log2) = test_ctx(policy);
        run(&ctx2, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert_eq!(
            dest.content("/115open/backup/a.txt"),
            Some(b"version-2-longer".to_vec())
        );
        assert_eq!(
            store.list_pending(1).unwrap().len(),
            0,
            "成功后没有待清理记录"
        );
    }

    #[tokio::test]
    async fn 批次里个别失败不影响其它文件() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = opts(src.path().to_str().unwrap());

        // 让第一次上传失败一个文件；批量路径下应继续处理其余文件
        *dest.fail_uploads.lock().unwrap() = 1;
        let mut policy = fast_policy();
        policy.upload_batch = 64;
        policy.max_failures = 5;
        let (ctx, _log) = test_ctx(policy);
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert_eq!(dest.upload_count(), 1, "失败一个，另一个照常上传");
        assert_eq!(
            store.list_pending(1).unwrap().len(),
            0,
            "失败的临时文件也要清掉记录"
        );
    }

    #[tokio::test]
    async fn 同步删除只删索引里的文件() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let mut o = opts(src.path().to_str().unwrap());
        o.sync_delete = true;

        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert!(dest.exists("/115open/backup/sub/b.txt"));

        std::fs::remove_file(src.path().join("sub/b.txt")).unwrap();
        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert!(
            !dest.exists("/115open/backup/sub/b.txt"),
            "源端已删，云端也应删"
        );
        assert!(dest.exists("/115open/backup/a.txt"), "其它文件不能动");
    }

    #[tokio::test]
    async fn 源目录为空时不执行同步删除() {
        let src = tempfile::tempdir().unwrap();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        dest.put("/115open/backup/keep.txt", b"keep");
        let mut o = opts(src.path().to_str().unwrap());
        o.sync_delete = true;
        // 索引里先记一条，模拟之前备份过
        store
            .upsert_file(&index_row(1, "keep.txt", 4, 0, "/115open/backup/keep.txt"))
            .unwrap();

        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert!(
            dest.exists("/115open/backup/keep.txt"),
            "空源目录不得清空云端"
        );
    }

    #[tokio::test]
    async fn 连续失败达到阈值就中止() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        *dest.fail_uploads.lock().unwrap() = 10;
        let o = opts(src.path().to_str().unwrap());

        let (ctx, _log) = test_ctx(fast_policy()); // max_failures = 2
        let result = run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o).await;
        assert!(
            matches!(result, Err(RunAbort::TooManyFailures(2))),
            "实际: {result:?}"
        );
        assert_eq!(ctx.stats_snapshot().failed, 2);
    }

    #[tokio::test]
    async fn 风控错误立刻中止整轮() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        *dest.risk_on.lock().unwrap() = Some("a.txt".to_string());
        let o = opts(src.path().to_str().unwrap());

        let (ctx, _log) = test_ctx(fast_policy());
        let result = run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o).await;
        assert!(
            matches!(result, Err(RunAbort::RiskControl(_))),
            "实际: {result:?}"
        );
    }

    #[tokio::test]
    async fn 不删除旧目录里的索引文件或临时文件() {
        let src = sample_source();
        let (_sd, store, id) = store_with_root_job("/115open/backup/current").await;
        let dest = Arc::new(FakeDest::new());
        let old = "/115open/backup/previous/x";
        let temp = "/115open/backup/previous/x.bmpart";
        dest.put(old, b"x");
        dest.put(temp, b"partial");
        store.upsert_file(&index_row(id, "x", 1, 0, old)).unwrap();
        store.add_pending(id, temp).unwrap();
        let mut o = opts(src.path().to_str().unwrap());
        o.sync_delete = true;
        let (ctx, _log) = test_ctx(fast_policy());
        run(
            &ctx,
            &as_dyn(&dest),
            &store,
            id,
            "/115open/backup/current",
            &o,
        )
        .await
        .unwrap();
        assert!(dest.exists(old));
        assert!(dest.exists(temp));
        assert_eq!(store.list_pending(id).unwrap().len(), 1);
        assert_eq!(dest.list_count(), 0);
    }

    #[tokio::test]
    async fn 中断留下的临时文件会被清理() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        dest.put("/115open/backup/stale.bin.bmpart", b"partial");
        store
            .add_pending(1, "/115open/backup/stale.bin.bmpart")
            .unwrap();
        let o = opts(src.path().to_str().unwrap());

        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert!(!dest.exists("/115open/backup/stale.bin.bmpart"));
        assert!(store.list_pending(1).unwrap().is_empty());
    }

    #[tokio::test]
    async fn 上传校验通过后删除本地文件() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let mut o = opts(src.path().to_str().unwrap());
        o.delete_local = true;

        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();

        assert_eq!(dest.upload_count(), 2);
        assert_eq!(ctx.stats_snapshot().local_deleted, 2);
        assert!(!src.path().join("a.txt").exists(), "本地上传后应删除");
        assert!(!src.path().join("sub/b.txt").exists());
        assert!(!src.path().join("sub").exists(), "空目录也应清理");
        // @eaDir 被排除，本地文件不该动
        assert!(src.path().join("@eaDir/thumb.jpg").exists());
        // 云端有文件
        assert!(dest.exists("/115open/backup/a.txt"));
    }

    #[tokio::test]
    async fn 上传失败时不动本地文件() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        *dest.fail_uploads.lock().unwrap() = 10;
        let mut o = opts(src.path().to_str().unwrap());
        o.delete_local = true;

        let (ctx, _log) = test_ctx(fast_policy());
        let _ = run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o).await;
        assert!(src.path().join("a.txt").exists(), "上传失败不能删本地");
        assert!(src.path().join("sub/b.txt").exists());
        assert_eq!(ctx.stats_snapshot().local_deleted, 0);
    }

    #[tokio::test]
    async fn 删本地可以改为移到回收目录() {
        let src = sample_source();
        let trash = tempfile::tempdir().unwrap();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let mut o = opts(src.path().to_str().unwrap());
        o.delete_local = true;
        o.local_trash = Some(trash.path().to_string_lossy().to_string());

        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert!(!src.path().join("a.txt").exists());
        assert!(trash.path().join("a.txt").exists(), "应移到回收目录");
        assert!(trash.path().join("sub/b.txt").exists());
    }

    #[tokio::test]
    async fn 与同步删除互斥() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let mut o = opts(src.path().to_str().unwrap());
        o.delete_local = true;
        o.sync_delete = true;
        let (ctx, _log) = test_ctx(fast_policy());
        let result = run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o).await;
        assert!(
            matches!(result, Err(RunAbort::Error(_))),
            "实际: {result:?}"
        );
        assert!(src.path().join("a.txt").exists(), "校验失败不能删本地");
    }

    #[tokio::test]
    async fn 已确认在云端的旧文件也会被清理() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        // 第一次不带删本地，建立索引
        let o1 = opts(src.path().to_str().unwrap());
        let (ctx1, _l1) = test_ctx(fast_policy());
        run(&ctx1, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o1)
            .await
            .unwrap();
        assert!(src.path().join("a.txt").exists());

        // 第二次打开删本地：文件未变化，但索引里有记录 → 直接清本地
        let mut o2 = opts(src.path().to_str().unwrap());
        o2.delete_local = true;
        let (ctx2, _l2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o2)
            .await
            .unwrap();
        assert_eq!(dest.upload_count(), 2, "未变化不应重传");
        assert!(!src.path().join("a.txt").exists());
        assert_eq!(ctx2.stats_snapshot().local_deleted, 2);
    }

    #[test]
    fn 体积格式化() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1023), "1023 B");
        assert_eq!(human(1024), "1.0 KiB");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(human(5 * 1024 * 1024 * 1024), "5.0 GiB");
    }

    #[test]
    fn 非法规则要报错() {
        assert!(compile(&["[".to_string()]).is_err());
        assert!(compile(&["*.mkv".to_string()]).is_ok());
    }

    #[tokio::test]
    async fn 删除标记会删掉云端对应文件() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = opts(src.path().to_str().unwrap());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert!(dest.exists("/115open/backup/a.txt"));

        // 源端删掉 a.txt，客户端写删除标记
        std::fs::remove_file(src.path().join("a.txt")).unwrap();
        std::fs::write(src.path().join(".qm-delete"), r#"["a.txt"]"#).unwrap();

        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();

        assert!(!dest.exists("/115open/backup/a.txt"), "云端应删除");
        assert!(dest.exists("/115open/backup/sub/b.txt"), "别的文件不动");
        assert!(!src.path().join(".qm-delete").exists(), "标记应被删除");
        assert!(
            store
                .load_files(1)
                .unwrap()
                .iter()
                .all(|r| r.rel != "a.txt"),
            "索引行应删除"
        );
        assert_eq!(ctx2.stats_snapshot().deleted, 1);
    }

    #[tokio::test]
    async fn 只有删除标记时也会执行删除() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = opts(src.path().to_str().unwrap());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();

        std::fs::remove_file(src.path().join("a.txt")).unwrap();
        std::fs::remove_file(src.path().join("sub/b.txt")).unwrap();
        std::fs::write(src.path().join(".qm-delete"), r#"["a.txt", "sub/b.txt"]"#).unwrap();

        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();

        assert!(!dest.exists("/115open/backup/a.txt"));
        assert!(!dest.exists("/115open/backup/sub/b.txt"));
        assert!(!src.path().join(".qm-delete").exists());
        assert_eq!(ctx2.stats_snapshot().deleted, 2);
    }

    #[tokio::test]
    async fn 子目录的删除标记与越界路径() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = opts(src.path().to_str().unwrap());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();

        // sub/.qm-delete 里的路径相对 sub；同时混入一个越界路径
        std::fs::remove_file(src.path().join("sub/b.txt")).unwrap();
        std::fs::write(
            src.path().join("sub/.qm-delete"),
            r#"["b.txt", "../a.txt"]"#,
        )
        .unwrap();

        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();

        assert!(
            !dest.exists("/115open/backup/sub/b.txt"),
            "子目录标记应生效"
        );
        assert!(dest.exists("/115open/backup/a.txt"), "越界路径不能删");
        assert!(!src.path().join("sub/.qm-delete").exists());
    }

    #[test]
    fn 删除前复核文件是否仍与扫描一致() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"aaa").unwrap();

        let make = |p: &Path| {
            let meta = std::fs::metadata(p).unwrap();
            LocalFile {
                rel: "a.txt".to_string(),
                size: meta.len() as i64,
                mtime_ns: crate::jobs::mtime_ns(&meta),
                abs: p.to_string_lossy().to_string(),
            }
        };

        let f = make(&path);
        assert!(local_still_matches(&f), "刚写入的文件应一致");

        // 大小变了：删掉会把客户端刚换上的新版本弄丢
        std::fs::write(&path, b"aaaa").unwrap();
        assert!(!local_still_matches(&f));

        // 大小相同但 mtime 变了
        std::fs::write(&path, b"bbb").unwrap();
        let f2 = make(&path);
        assert!(local_still_matches(&f2));
        let times = std::fs::FileTimes::new()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000));
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(times)
            .unwrap();
        assert!(!local_still_matches(&f2), "mtime 变了不能删");

        // 文件已经不存在
        std::fs::remove_file(&path).unwrap();
        assert!(!local_still_matches(&f2));
    }

    // ---------- 多设备入站 ----------

    fn inbound_opts(source: &str) -> MirrorOptions {
        let mut o = opts(source);
        o.delete_local = true;
        o.inbound = Some(crate::model::InboundOptions {
            isolate_after: 2,
            budget_bytes: 0,
            reserve_bytes: 0,
            pressure_batch: 2,
        });
        o
    }

    /// 建一个真实的任务行（入站三表有外键，测试也必须用真实 job_id）。
    async fn store_with_job() -> (tempfile::TempDir, Store, i64) {
        let (sd, store) = test_store().await;
        let dest_id = store
            .insert_destination("测试目的地", "clouddrive2", "{}", None)
            .unwrap();
        let job_id = store
            .insert_job(
                "入站测试",
                true,
                "mirror",
                dest_id,
                "/115open/inbox",
                None,
                None,
                "{}",
                None,
            )
            .unwrap();
        (sd, store, job_id)
    }

    #[tokio::test]
    async fn 新计划等待首次推送但不掩盖挂载或设备目录丢失() {
        let (_sd, store, id) = store_with_job().await;
        let src = tempfile::tempdir().unwrap();
        let path = src.path().join("新计划");
        let o = inbound_opts(path.to_str().unwrap());
        let dest = std::sync::Arc::new(FakeDest::new());
        let (ctx, _log) = test_ctx(fast_policy());
        let remote = as_dyn(&dest);
        run(&ctx, &remote, &store, id, "/inbox", &o).await.unwrap();
        assert!(!path.exists());
        assert_eq!(dest.list_count(), 0);
        let missing = inbound_opts(path.join("子目录").to_str().unwrap());
        assert!(run(&ctx, &remote, &store, id, "/inbox", &missing).await.is_err());
        store.register_inbound_device(id, "pc", None).unwrap();
        store.manage(id, "pc", "test").unwrap();
        store.manage(id, "pc2", "test").unwrap();
        run(&ctx, &remote, &store, id, "/inbox", &o).await.unwrap();
        assert!(!path.exists());
        assert_eq!(dest.list_count(), 0);
        std::fs::create_dir(&path).unwrap();
        assert!(first_push_pending(&store, id, &o.source).await.unwrap());
        std::fs::write(path.join("标记"), b"").unwrap();
        assert!(!first_push_pending(&store, id, &o.source).await.unwrap());
        std::fs::remove_dir_all(&path).unwrap();
        store.touch_inbound_device(id, "pc2", 1).unwrap();
        assert!(run(&ctx, &remote, &store, id, "/inbox", &o).await.is_err());
    }

    /// 造一个「投递队列」源目录：设备目录 + 足够老的文件（跳过 120 秒静置门槛）。
    fn inbox_with(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3_600);
        for (rel, content) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            let times = std::fs::FileTimes::new().set_modified(old);
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(times)
                .unwrap();
        }
        dir
    }

    #[tokio::test]
    async fn 空队列只消费每台设备最新的合法容量标记() {
        let src = inbox_with(&[
            ("pc/.qm-capacity-v1-1-321-2.tmp", b""),
            ("pc/.qm-capacity-v1-2-0-0.tmp", b""),
            ("phone/.qm-capacity-v1-3-5000000000-1.tmp", b""),
            ("other/.qm-capacity-v1-5-7-1.tmp", b"x"),
            ("pc/nested/.qm-capacity-v1-4-9-1.tmp", b""),
            ("bad/.qm-capacity-v1-5-999999999999999999999-1.tmp", b""),
        ]);
        let (_sd, store, id) = store_with_job().await;
        store.set_inbound_device_trusted(id, "pc", true).unwrap();
        let dest = Arc::new(FakeDest::new());
        let mut opts = inbound_opts(src.path().to_str().unwrap());
        opts.exclude.push("*.tmp".into());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &as_dyn(&dest), &store, id, "/inbox", &opts).await.unwrap();
        let devices = store.list_inbound_devices(id).unwrap();
        assert_eq!(devices.len(), 2);
        assert!(devices[0].trusted);
        assert_eq!(devices[0].source_bytes, Some(0));
        assert_eq!(devices[1].source_bytes, Some(5_000_000_000));
        assert_eq!(devices[1].source_files, Some(1));
        assert!(!devices[1].trusted);
        assert!(devices[1].last_success_at.is_none());
        assert!(!src.path().join("pc/.qm-capacity-v1-2-0-0.tmp").exists());
        assert!(src.path().join("other/.qm-capacity-v1-5-7-1.tmp").exists());
        assert!(src.path().join("pc/nested/.qm-capacity-v1-4-9-1.tmp").exists());
        assert_eq!(ctx.stats_snapshot().scanned, 0);
        assert_eq!(dest.list_count(), 0);
        assert!(store.load_files(id).unwrap().is_empty());
        store.save_device_capacity(id, "pc", 10, 1, 1).unwrap();
        assert_eq!(store.list_inbound_devices(id).unwrap()[0].source_bytes, Some(0));
    }

    #[tokio::test]
    async fn 转存仅在正式文件通过核对后生成内容回执() {
        let rel = "mac/转存-0123456789abcdef0123/0123456789abcdef0123456789abcdef/Users/a.txt";
        let src = inbox_with(&[(rel, b"abc")]);
        let (_sd, store, job_id) = store_with_job().await;
        let dest = Arc::new(FakeDest::new());
        let opts = inbound_opts(src.path().to_str().unwrap());
        let remote = "/115open/inbox";
        let query = [(rel.to_string(), 3)];
        let (ctx, _log) = test_ctx(fast_policy());
        *dest.risk_stat_on.lock().unwrap() = Some("a.txt".into());
        let result = run(&ctx, &as_dyn(&dest), &store, job_id, remote, &opts).await;
        assert!(matches!(result, Err(RunAbort::RiskControl(_))));
        assert!(src.path().join(rel).exists());
        assert_eq!(
            store.transfer_hashes(job_id, remote, &query).unwrap(),
            [None]
        );

        *dest.risk_stat_on.lock().unwrap() = None;
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &as_dyn(&dest), &store, job_id, remote, &opts)
            .await
            .unwrap();
        assert!(!src.path().join(rel).exists());
        assert_eq!(dest.list_count(), 0);
        assert_eq!(
            store.transfer_hashes(job_id, remote, &query).unwrap(),
            [Some("a9993e364706816aba3e25717850c26c9cd0d89d".into())]
        );
        assert_eq!(
            store.transfer_hashes(job_id, "/other", &query).unwrap(),
            [None]
        );
        assert_eq!(
            store
                .transfer_hashes(job_id, remote, &[(rel.into(), 4)])
                .unwrap(),
            [None]
        );
    }

    #[tokio::test]
    async fn 投递模式上传后清空队列并登记设备() {
        let src = inbox_with(&[("laptop/photos/a.jpg", b"aaa"), ("phone/b.txt", b"bb")]);
        let (_sd, store, job_id) = store_with_job().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = inbound_opts(src.path().to_str().unwrap());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();

        assert!(dest.exists("/115open/inbox/laptop/photos/a.jpg"));
        assert!(dest.exists("/115open/inbox/phone/b.txt"));
        assert!(!src.path().join("laptop/photos/a.jpg").exists(), "队列应清空");
        assert!(!src.path().join("phone/b.txt").exists());
        let devices = store.list_inbound_devices(job_id).unwrap();
        assert_eq!(devices.len(), 2);
        assert!(devices.iter().all(|d| !d.trusted), "自动登记不等于可信");
        assert!(devices.iter().all(|d| d.last_success_at.is_some()));
        let stats = ctx.stats_snapshot();
        assert_eq!(stats.initial_backlog, 2);
        assert_eq!((stats.backlog_files, stats.backlog_bytes), (0, 0));
        assert!(stats.scan_at.is_some());
    }

    #[tokio::test]
    async fn 投递模式跳过客户端半成品与刚写入的文件() {
        let src = inbox_with(&[("laptop/ok.bin", b"ok")]);
        // 半成品：名字就带 .part
        std::fs::write(src.path().join("laptop/half.part"), b"xx").unwrap();
        // 刚写入：mtime 是现在
        std::fs::write(src.path().join("laptop/fresh.bin"), b"yy").unwrap();

        let (_sd, store, job_id) = store_with_job().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = inbound_opts(src.path().to_str().unwrap());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();

        assert!(dest.exists("/115open/inbox/laptop/ok.bin"));
        assert!(!dest.exists("/115open/inbox/laptop/half.part"), "半成品不能传");
        assert!(!dest.exists("/115open/inbox/laptop/fresh.bin"), "刚写入的下轮再传");
        // 下一轮它仍然在队列里，不会被误删
        assert!(src.path().join("laptop/fresh.bin").exists());
        let stats = ctx.stats_snapshot();
        assert_eq!(stats.settling, 2);
        assert_eq!((stats.backlog_files, stats.backlog_bytes), (2, 4));
    }

    #[tokio::test]
    async fn 投递模式禁止同步删除_也不做首次认领() {
        let src = inbox_with(&[("laptop/a.txt", b"aaa")]);
        let (_sd, store, job_id) = store_with_job().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let mut o = inbound_opts(src.path().to_str().unwrap());
        o.sync_delete = true;
        let (ctx, _log) = test_ctx(fast_policy());
        let err = run(&ctx, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("同步删除"));

        // 不认领：远端已有一份同大小文件，仍然要重新上传（队列副本是瞬态的）
        let mut o = inbound_opts(src.path().to_str().unwrap());
        o.sync_delete = false;
        let (_sd2, store2, job_id2) = store_with_job().await;
        let dest2 = std::sync::Arc::new(FakeDest::new());
        dest2.put("/115open/inbox/laptop/a.txt", b"aaa");
        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest2)), &store2, job_id2, "/115open/inbox", &o)
            .await
            .unwrap();
        assert_eq!(dest2.list_count(), 0, "入站模式不读远端目录");
        assert_eq!(dest2.upload_count(), 1, "应重新上传一次");
    }

    #[tokio::test]
    async fn 投递模式连续失败后隔离_内容变化自动放行() {
        let src = inbox_with(&[("laptop/bad.bin", b"bad"), ("laptop/good.bin", b"good")]);
        let (_sd, store, job_id) = store_with_job().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = inbound_opts(src.path().to_str().unwrap());

        // 第一轮：bad.bin 失败
        dest.fail_paths.lock().unwrap().insert("bad.bin".to_string());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();
        assert!(dest.exists("/115open/inbox/laptop/good.bin"));

        // 第二轮：还是失败 → 达到阈值 2，进隔离
        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();
        let failures = store.load_inbound_failures(job_id).unwrap();
        let bad = failures.iter().find(|r| r.rel.ends_with("bad.bin")).unwrap();
        assert!(bad.quarantined, "连续两轮失败应被隔离");

        // 第三轮：不再尝试上传 bad.bin
        let before = dest.upload_count();
        let (ctx3, _log3) = test_ctx(fast_policy());
        run(&ctx3, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();
        assert_eq!(dest.upload_count(), before, "隔离后不该再尝试");

        // 内容变化 → 自动放行
        dest.fail_paths.lock().unwrap().clear();
        std::fs::write(src.path().join("laptop/bad.bin"), b"fixed").unwrap();
        let times = std::fs::FileTimes::new()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3_600));
        std::fs::OpenOptions::new()
            .write(true)
            .open(src.path().join("laptop/bad.bin"))
            .unwrap()
            .set_times(times)
            .unwrap();
        let (ctx4, _log4) = test_ctx(fast_policy());
        run(&ctx4, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();
        assert!(dest.exists("/115open/inbox/laptop/bad.bin"), "修好后应传上去");
    }

    #[tokio::test]
    async fn 投递模式拒绝不重放且单次确认不授予设备信任() {
        let src = inbox_with(&[("pc/a", b"a"), ("pc/b", b"b"), ("pc/c", b"c")]);
        let (_sd, store, job_id) = store_with_job().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let opts = inbound_opts(src.path().to_str().unwrap());
        let round = || async {
            let (ctx, _log) = test_ctx(fast_policy());
            run(&ctx, &as_dyn(&dest), &store, job_id, "/115open/inbox", &opts)
                .await
                .unwrap();
        };
        round().await;
        let marker = src.path().join("pc/.qm-delete");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, r#"["a","b","c"]"#).unwrap();
        round().await;
        let rows = store.list_open_tombstones(job_id).unwrap();
        let a = rows.iter().find(|r| r.rel == "pc/a").unwrap().id;
        let b = rows.iter().find(|r| r.rel == "pc/b").unwrap().id;
        let c = rows.iter().find(|r| r.rel == "pc/c").unwrap().id;
        assert!(store.review_tombstone(job_id, c, true).unwrap());
        // 客户端撤回 c，重写同一标记不能让 a 重新入账。
        std::fs::write(&marker, r#"["a","b"]"#).unwrap();
        assert!(store.review_tombstone(job_id, a, false).unwrap());
        assert!(!store.review_tombstone(job_id, a, true).unwrap());
        round().await;
        assert!(marker.exists());
        assert_eq!(store.list_open_tombstones(job_id).unwrap().len(), 1);
        assert!(store.review_tombstone(job_id, b, true).unwrap());
        assert!(!store.list_inbound_devices(job_id).unwrap()[0].trusted);
        // 即便此时另行信任设备，原标记中被拒绝的 a 也不能自动删除。
        store.set_inbound_device_trusted(job_id, "pc", true).unwrap();
        round().await;
        assert!(dest.exists("/115open/inbox/pc/a"));
        assert!(!dest.exists("/115open/inbox/pc/b"));
        assert!(!marker.exists());
        assert!(dest.exists("/115open/inbox/pc/c"));
        assert_eq!(store.list_tombstones(job_id, None, 50).unwrap().len(), 3);

        // 原标记已清理，同一路径的新请求可以正常执行。
        std::fs::write(&marker, r#"["a"]"#).unwrap();
        round().await;
        assert!(!dest.exists("/115open/inbox/pc/a"));
    }

    #[tokio::test]
    async fn 投递模式的删除标记只作用于本设备目录() {
        let src = inbox_with(&[("laptop/a.txt", b"aaa"), ("phone/b.txt", b"bbb")]);
        let (_sd, store, job_id) = store_with_job().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = inbound_opts(src.path().to_str().unwrap());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();
        // 两台设备都确认
        store.set_inbound_device_trusted(job_id, "laptop", true).unwrap();
        store.set_inbound_device_trusted(job_id, "phone", true).unwrap();

        // 上传成功后队列已被清空（delete_local 会顺手删掉空目录），
        // 这里重建设备目录再写标记。laptop 的标记只声明删自己的，跨设备的那条必须被拒。
        std::fs::create_dir_all(src.path().join("laptop")).unwrap();
        std::fs::write(
            src.path().join("laptop/.qm-delete"),
            r#"["a.txt", "../phone/b.txt", "phone/b.txt"]"#,
        )
        .unwrap();

        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();

        assert!(!dest.exists("/115open/inbox/laptop/a.txt"), "本设备的应删除");
        assert!(
            dest.exists("/115open/inbox/phone/b.txt"),
            "跨设备的删除必须被拒"
        );
        // 越权那条被拒：既不能删云端，也不该留成待执行状态
        let all = store.list_tombstones(job_id, None, 50).unwrap();
        let cross = all
            .iter()
            .find(|r| r.rel.contains("phone"))
            .expect("越权请求应留痕");
        assert!(
            cross.status == "skipped" || cross.status == "pending_confirm",
            "越权请求不能自动执行，实际状态: {}",
            cross.status
        );
        assert!(store.list_open_tombstones(job_id).unwrap().is_empty());
    }

    #[tokio::test]
    async fn 投递模式本地仍有同名文件时不删云端() {
        let src = inbox_with(&[("laptop/a.txt", b"aaa")]);
        let (_sd, store, job_id) = store_with_job().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = inbound_opts(src.path().to_str().unwrap());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();
        store.set_inbound_device_trusted(job_id, "laptop", true).unwrap();

        // 客户端重新放回了同名文件（还没传），同时写了删除标记。
        // 本地仍存在 → 删除意图被忽略，云端保留（可能是新版本的前身）。
        std::fs::create_dir_all(src.path().join("laptop")).unwrap();
        std::fs::write(src.path().join("laptop/a.txt"), b"new").unwrap();
        std::fs::write(src.path().join("laptop/.qm-delete"), r#"["a.txt"]"#).unwrap();

        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();

        assert!(
            dest.exists("/115open/inbox/laptop/a.txt"),
            "本地仍存在时不能删云端（可能是新版本）"
        );
    }

    #[tokio::test]
    async fn 标记竞争_撤回_重建_与部分失败都不会执行旧请求() {
        let src = inbox_with(&[("pc/a", b"a"), ("pc/b", b"b"), ("pc/c", b"c")]);
        let (_sd, store, job_id) = store_with_job().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let opts = inbound_opts(src.path().to_str().unwrap());
        let dyn_dest: std::sync::Arc<dyn Destination> = dest.clone();
        let round = || async {
            let (ctx, _log) = test_ctx(fast_policy());
            run(&ctx, &dyn_dest, &store, job_id, "/115open/inbox", &opts)
                .await
                .unwrap();
        };
        round().await;
        store.set_inbound_device_trusted(job_id, "pc", true).unwrap();

        let marker = src.path().join("pc/.qm-delete");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();

        let marker_str = marker.to_string_lossy().to_string();

        // 1) 客户端撤回整份标记（写空数组）：请求作废，云端不动，标记被清理。
        std::fs::write(&marker, r#"["a"]"#).unwrap();
        std::fs::write(&marker, "[]").unwrap();
        round().await;
        assert!(dest.exists("/115open/inbox/pc/a"), "撤回的请求不得执行");
        assert!(
            store.list_tombstones(job_id, None, 50).unwrap().is_empty(),
            "空标记里没有路径，不该入账"
        );

        // 2) 正常删除一条，标记处理完被服务端删掉、账本置为已消费。
        std::fs::write(&marker, r#"["b"]"#).unwrap();
        round().await;
        assert!(!dest.exists("/115open/inbox/pc/b"));
        assert!(!marker.exists(), "处理完的标记应被删除");
        let b_first = store
            .list_tombstones(job_id, None, 50)
            .unwrap()
            .into_iter()
            .find(|r| r.rel == "pc/b")
            .unwrap()
            .id;
        assert_eq!(store.list_open_tombstones(job_id).unwrap().len(), 0);

        // 3) 同名标记重建同一路径：旧账本已消费，必须另起一行新请求，
        //    不能复用旧行的 id（否则旧审批会作用到新请求上）。
        //    这里 b 已在云端被删，先把索引和状态还原成「云端还有」。
        dest.put("/115open/inbox/pc/b", b"b");
        store
            .upsert_file(&crate::jobs::index_row(job_id, "pc/b", 1, 1, "/115open/inbox/pc/b"))
            .unwrap();
        std::fs::write(&marker, r#"["b"]"#).unwrap();
        round().await;
        let b_second = store
            .list_tombstones(job_id, None, 50)
            .unwrap()
            .into_iter()
            .filter(|r| r.rel == "pc/b")
            .max_by_key(|r| r.id)
            .unwrap()
            .id;
        assert!(b_second > b_first, "重建的标记是一次新请求");
        assert!(!dest.exists("/115open/inbox/pc/b"), "新请求正常执行");

        // 4) 已拒绝项不重放：写一条待确认请求并拒绝，下一轮不得执行。
        dest.put("/115open/inbox/pc/c", b"c");
        store
            .upsert_file(&crate::jobs::index_row(job_id, "pc/c", 1, 1, "/115open/inbox/pc/c"))
            .unwrap();
        store
            .ingest_tombstone(
                job_id,
                &marker_str,
                "pc/c",
                Some("pc"),
                "marker",
                crate::model::tombstone_status::PENDING_CONFIRM,
                Some("测试"),
            )
            .unwrap();
        let c_id = store
            .list_tombstones(job_id, None, 50)
            .unwrap()
            .into_iter()
            .filter(|r| r.rel == "pc/c")
            .max_by_key(|r| r.id)
            .unwrap()
            .id;
        assert!(store.review_tombstone(job_id, c_id, false).unwrap());
        round().await;
        assert!(dest.exists("/115open/inbox/pc/c"), "已拒绝的请求不能重放");

        // 5) 标记删除后账本没来得及消费（模拟中断）：同名路径重复入账是幂等的，
        //    不会凭空多出一行「待执行」。
        let before = store
            .list_tombstones(job_id, None, 50)
            .unwrap()
            .iter()
            .filter(|r| r.rel == "pc/c")
            .count();
        store
            .ingest_tombstone(
                job_id,
                &marker_str,
                "pc/c",
                Some("pc"),
                "marker",
                crate::model::tombstone_status::REJECTED,
                Some("已人工拒绝"),
            )
            .unwrap();
        let after = store
            .list_tombstones(job_id, None, 50)
            .unwrap()
            .iter()
            .filter(|r| r.rel == "pc/c")
            .count();
        assert_eq!(after, before, "未消费的同标记同路径入账应幂等");
    }

    #[tokio::test]
    async fn 扫描不完整时不执行云端删除() {
        let src = inbox_with(&[("pc/a.txt", b"aaa")]);
        let (_sd, store, job_id) = store_with_job().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        let o = inbound_opts(src.path().to_str().unwrap());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();
        store.set_inbound_device_trusted(job_id, "pc", true).unwrap();
        assert!(dest.exists("/115open/inbox/pc/a.txt"));

        // 建一个读不出来的子目录 + 一份要求删除 a.txt 的标记。
        // a.txt 确实不在本地了，但扫描不完整时不能据此认定「本地已不存在」。
        let blocked = src.path().join("pc/blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("hidden.txt"), b"zzz").unwrap();
        std::fs::write(src.path().join("pc/.qm-delete"), r#"["a.txt"]"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        }

        let (ctx2, _log2) = test_ctx(fast_policy());
        run(&ctx2, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
            .await
            .unwrap();

        #[cfg(unix)]
        {
            assert!(
                ctx2.stats_snapshot().scan_incomplete,
                "不完整扫描要记进统计"
            );
            assert!(
                dest.exists("/115open/inbox/pc/a.txt"),
                "扫描不完整时不得删云端"
            );
            // 标记保留，下一轮扫描完整后重新校验（这里先恢复权限再跑一轮）。
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::remove_dir_all(&blocked).unwrap();
            let (ctx3, _log3) = test_ctx(fast_policy());
            run(&ctx3, &(as_dyn(&dest)), &store, job_id, "/115open/inbox", &o)
                .await
                .unwrap();
            assert!(
                !dest.exists("/115open/inbox/pc/a.txt"),
                "扫描恢复后删除请求应正常执行"
            );
        }
        #[cfg(not(unix))]
        {
            // 非 Unix 上 root 也能读 0o000 目录，这条用例只在权限生效的平台上有意义。
            let _ = (ctx2, &dest);
        }
        // 保持 root 运行时也能清理现场
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&blocked);
        }
    }

    #[tokio::test]
    async fn 普通镜像任务不受入站规则影响() {
        let src = sample_source();
        let (_sd, store) = test_store().await;
        let dest = std::sync::Arc::new(FakeDest::new());
        // 普通任务：不开 inbound，delete_local 关，sync_delete 关
        let o = opts(src.path().to_str().unwrap());
        let (ctx, _log) = test_ctx(fast_policy());
        run(&ctx, &(as_dyn(&dest)), &store, 1, "/115open/backup", &o)
            .await
            .unwrap();
        assert!(dest.exists("/115open/backup/a.txt"));
        assert!(src.path().join("a.txt").exists(), "普通任务不删本地");
        // 也不该产生设备登记
        assert!(store.list_inbound_devices(1).unwrap().is_empty());
    }
}
