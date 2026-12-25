// 运行前只读预览。只使用本机文件元数据、删除标记和 SQLite，不建立目的地连接。
use super::{ArchiveOptions, JobKind, MirrorOptions, MysqlOptions};
use crate::destination::{join_path, split_path};
use crate::jobs::{LocalFile, ScanResult, inbound, mirror, mysql, scan_local};
use crate::model::{FileRow, JobRow, tombstone_status as ts};
use crate::store::Store;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;

#[derive(Default, Serialize)]
struct Group {
    count: u64,
    bytes: u64,
    sample: Vec<String>,
}

impl Group {
    fn add(&mut self, rel: &str, size: i64) {
        self.count += 1;
        self.bytes = self.bytes.saturating_add(size.max(0) as u64);
        if self.sample.len() < 12 {
            self.sample.push(rel.to_owned());
        }
    }
}

pub(super) fn build(store: &Store, job: &JobRow, waiting: bool) -> Result<Value, String> {
    let dest = store
        .get_destination(job.destination_id)?
        .ok_or("目的地不存在")?;
    let root = dest.config()?.root;
    let mut notes = Vec::new();
    if dest.secret_sealed.is_none() {
        notes.push("目的地尚未填写凭据，运行前请先补齐。".to_string());
    }
    let pending = store.list_pending(job.id)?;
    if !pending.is_empty() {
        notes.push(format!(
            "另有 {} 条中断上传记录，运行时只清理当前任务范围内的临时文件。",
            pending.len()
        ));
    }
    let parse_err = |e: serde_json::Error| format!("任务参数损坏: {e}");
    let mut result = match job.kind()? {
        JobKind::Mirror => {
            let opts: MirrorOptions = serde_json::from_str(&job.options_json).map_err(parse_err)?;
            let title = if opts.inbound.is_some() {
                "NAS 上传计划"
            } else {
                "目录镜像"
            };
            files(store, job, &opts, &root, waiting, title, &mut notes)?
        }
        JobKind::Archive => {
            let opts: ArchiveOptions =
                serde_json::from_str(&job.options_json).map_err(parse_err)?;
            archive(store, job, "目录归档", &opts, None, &mut notes)?
        }
        JobKind::Mysql => {
            let sql: MysqlOptions = serde_json::from_str(&job.options_json).map_err(parse_err)?;
            let mode = sql.mode.trim().to_ascii_lowercase();
            let is_dump = matches!(mode.as_str(), "" | "dump");
            if !is_dump {
                notes.push(
                    "备份运行中的数据库文件可能产生不一致的副本，请先停库或使用文件系统快照。"
                        .into(),
                );
            }
            if mode == "mirror" {
                let opts = mysql::mirror_options(&sql);
                files(
                    store,
                    job,
                    &opts,
                    &root,
                    false,
                    "MySQL 数据目录镜像",
                    &mut notes,
                )?
            } else if is_dump || mode == "archive" {
                let opts = ArchiveOptions {
                    source: sql.source,
                    exclude: mysql::merged_excludes(&sql.exclude),
                    zstd_level: sql.zstd_level,
                    age_recipient: sql.age_recipient,
                };
                let title = if is_dump {
                    "MySQL 逻辑导出"
                } else {
                    "MySQL 数据目录归档"
                };
                archive(
                    store,
                    job,
                    title,
                    &opts,
                    is_dump.then_some(&sql.databases),
                    &mut notes,
                )?
            } else {
                return Err("未知的 MySQL 备份方式".into());
            }
        }
    };
    result["name"] = json!(job.name);
    result["destination"] = json!(dest.name);
    result["remote_dir"] = json!(job.remote_dir);
    result["notes"] = json!(notes);
    Ok(result)
}

// 归档只做配置推演。保留份数按目录独立计算，假设本轮每组均新增一份。
fn archive(
    store: &Store,
    job: &JobRow,
    title: &str,
    opts: &ArchiveOptions,
    databases: Option<&Vec<String>>,
    notes: &mut Vec<String>,
) -> Result<Value, String> {
    let source = match databases {
        Some(names) if names.is_empty() => "运行时自动发现非系统数据库".to_string(),
        Some(names) => format!("{} 个数据库 · {}", names.len(), names.join("、")),
        None => opts.source.clone(),
    };
    let mut deleted = Group::default();
    let mut known = true;
    if let Some(keep) = job.keep {
        if databases.is_some_and(|names| names.is_empty()) {
            known = false;
            notes.push("不连接数据库，无法确定本轮导出的库名和需要轮转的旧版本。".into());
        } else {
            let groups: HashSet<_> = match databases {
                Some(names) => names
                    .iter()
                    .map(|name| join_path(&job.remote_dir, name))
                    .collect(),
                None => HashSet::from([job.remote_dir.clone()]),
            };
            let mut counts = HashMap::new();
            for row in store.list_archives(job.id)? {
                let group = split_path(&row.remote_path).0;
                if groups.contains(&group) {
                    let count = counts.entry(group).or_insert(0i64);
                    *count += 1;
                    if *count >= keep.max(1) {
                        deleted.add(&row.remote_path, row.size);
                    }
                }
            }
        }
    }
    Ok(json!({
        "title": title, "source": source, "static_only": true,
        "zstd": opts.zstd_level, "encrypted": opts.age_recipient.as_deref().is_some_and(|s| !s.trim().is_empty()),
        "keep": job.keep, "deleted": known.then_some(deleted), "dump": databases.is_some(),
        "versions": databases.map_or(Some(1), |names| (!names.is_empty()).then_some(names.len())),
    }))
}

fn files(
    store: &Store,
    job: &JobRow,
    opts: &MirrorOptions,
    root: &str,
    waiting: bool,
    title: &str,
    notes: &mut Vec<String>,
) -> Result<Value, String> {
    let inbound = opts.inbound.is_some();
    let mut scan = if waiting {
        notes.push("等待设备首次推送，未创建或写入中转目录。".into());
        ScanResult::default()
    } else {
        scan_local(
            Path::new(&opts.source),
            &mirror::compile(&opts.include)?,
            &mirror::compile(&opts.exclude)?,
            &AtomicBool::new(false),
            inbound,
        )?
    };
    let index: HashMap<_, _> = store
        .load_files(job.id)?
        .into_iter()
        .map(|r| (r.rel.clone(), r))
        .collect();
    let first = !inbound && !opts.skip_adopt && index.is_empty() && !scan.files.is_empty();
    if first {
        notes.push(
            "首次运行可能按同名同大小认领云端文件，本次未读取云端，预计上传量为上限。".into(),
        );
    }
    if scan.unreadable > 0 {
        notes.push(format!(
            "有 {} 处无法读取，结果不完整。此时运行会跳过同步删除和删除标记。",
            scan.unreadable
        ));
    } else if opts.sync_delete && scan.files.is_empty() {
        notes.push("源目录为空或文件均已排除，已阻止同步删除。独立删除标记仍会单独检查。".into());
    } else if opts.sync_delete {
        notes.push(
            "已开启同步删除。修改排除规则也可能使旧文件被判为源端缺失，请核对删除清单。".into(),
        );
    }
    if opts.delete_local {
        let action = if opts
            .local_trash
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            "移入本地回收目录"
        } else {
            "从本地删除"
        };
        notes.push(format!(
            "已开启本地清理。上传成功或已有相同索引记录的文件，复核后会{action}。"
        ));
    }
    let (deleted, review) = deletions(store, job, opts, root, &scan, &index, notes)?;
    let scanned = scan.files.len();
    let mut unchanged = Group::default();
    let mut cleanup = Group::default();
    let mut deferred = Group::default();
    let mut changed = Vec::<LocalFile>::new();
    for file in std::mem::take(&mut scan.files) {
        let path = join_path(&job.remote_dir, &file.rel);
        if crate::manifest::is_reserved_path(root, &path) {
            scan.skipped_excluded += 1;
        } else if index
            .get(&file.rel)
            .is_some_and(|r| mirror::same_version(r, &file, &path))
        {
            unchanged.add(&file.rel, file.size);
            if opts.delete_local {
                cleanup.add(&file.rel, file.size);
            }
        } else {
            changed.push(file);
        }
    }
    let order = if let Some(config) = &opts.inbound {
        let failures = store
            .load_inbound_failures(job.id)?
            .into_iter()
            .map(|r| (r.rel.clone(), r))
            .collect();
        let (picked, quarantined) =
            inbound::pick_candidates(&changed, &failures, inbound::now_secs());
        let pressured =
            inbound::is_pressured(config.reserve_bytes, inbound::free_bytes_of(&opts.source));
        let cursor = store.get_setting(&format!("inbound_cursor_{}", job.id))?;
        let plan = inbound::plan_round(
            &changed,
            &picked,
            inbound::effective_budget(config, pressured),
            cursor.as_deref(),
        );
        let selected: HashSet<_> = plan.order.iter().copied().collect();
        for (i, file) in changed.iter().enumerate() {
            if !selected.contains(&i) {
                deferred.add(&file.rel, file.size);
            }
        }
        if deferred.count > 0 {
            notes.push(format!("本轮暂不上传 {} 个文件，含 {} 个隔离文件。其余为临时文件、刚写入或超过本轮预算的文件。", deferred.count, quarantined));
        }
        plan.order
    } else {
        (0..changed.len()).collect()
    };
    let mut added = Group::default();
    let mut modified = Group::default();
    let mut uploads = Group::default();
    for i in order {
        let file = &changed[i];
        if index
            .get(&file.rel)
            .is_some_and(|row| mirror::indexed_target(row, &job.remote_dir, Some(root)))
        {
            modified.add(&file.rel, file.size);
        } else {
            added.add(&file.rel, file.size);
        }
        uploads.add(&file.rel, file.size);
        if opts.delete_local {
            cleanup.add(&file.rel, file.size);
        }
    }
    Ok(json!({
        "title": title, "source": opts.source, "scanned": scanned, "first_run": first,
        "excluded": scan.skipped_excluded, "symlinks": scan.skipped_symlinks,
        "unreadable": scan.unreadable, "sample": uploads.sample, "candidates": uploads.count,
        "upload_bytes": uploads.bytes, "unchanged": unchanged.count, "unchanged_bytes": unchanged.bytes,
        "added": added, "modified": modified, "deleted": deleted, "review": review,
        "cleanup": cleanup, "deferred": deferred,
    }))
}

// 同步删除只处理已索引的消失文件。入站删除须沿用旧决定，不能写入或消费账本。
fn deletions(
    store: &Store,
    job: &JobRow,
    opts: &MirrorOptions,
    root: &str,
    scan: &ScanResult,
    index: &HashMap<String, FileRow>,
    notes: &mut Vec<String>,
) -> Result<(Group, Group), String> {
    let mut deleted = Group::default();
    let mut review = Group::default();
    if scan.unreadable > 0 || (!opts.sync_delete && scan.tombstones.is_empty()) {
        return Ok((deleted, review));
    }
    let local: HashMap<_, _> = scan
        .files
        .iter()
        .map(|f| (f.rel.as_str(), f.size))
        .collect();
    let mut targets = BTreeMap::new();
    if opts.sync_delete && !local.is_empty() {
        for row in index.values() {
            if !local.contains_key(row.rel.as_str())
                && mirror::indexed_target(row, &job.remote_dir, Some(root))
            {
                targets.insert(row.rel.clone(), row.size);
            }
        }
    }
    let inbound = opts.inbound.is_some();
    if !scan.tombstones.is_empty() && (inbound || store.api_grant(job.id)?.is_none()) {
        let decisions = store.marker_decisions(job.id)?;
        let trusted: HashSet<_> = store
            .list_inbound_devices(job.id)?
            .into_iter()
            .filter(|d| d.trusted)
            .map(|d| d.name)
            .collect();
        let mut invalid = 0;
        for (marker, dir) in &scan.tombstones {
            let Some(rels) = std::fs::read_to_string(marker)
                .ok()
                .and_then(|text| mirror::marker_rels(&text))
            else {
                invalid += 1;
                continue;
            };
            for rel in rels {
                let rel = rel.trim();
                if !mirror::is_safe_rel(rel) {
                    invalid += 1;
                    continue;
                }
                let path = if dir.is_empty() {
                    rel.to_string()
                } else {
                    format!("{dir}/{rel}")
                };
                let old = index
                    .get(&path)
                    .filter(|r| mirror::indexed_target(r, &job.remote_dir, Some(root)));
                if inbound {
                    let device = inbound::device_key(&path);
                    let key = (marker.to_string_lossy().to_string(), path.clone());
                    let approved = match decisions.get(&key).map(String::as_str) {
                        Some(ts::PENDING | ts::FAILED) => true,
                        Some(ts::PENDING_CONFIRM) => false,
                        Some(_) => continue,
                        None => {
                            !dir.is_empty()
                                && dir.split('/').next() == Some(device.as_str())
                                && trusted.contains(&device)
                        }
                    };
                    if !approved {
                        review.add(&path, old.map_or(0, |r| r.size));
                        continue;
                    }
                    if local.contains_key(path.as_str()) {
                        continue;
                    }
                } else if let Some(&size) = local.get(path.as_str()) {
                    // 普通镜像的标记在上传之后执行，新上传的文件届时也可能被删除。
                    if !crate::manifest::is_reserved_path(root, &join_path(&job.remote_dir, &path))
                    {
                        targets.insert(path, size);
                    }
                    continue;
                }
                if let Some(row) = old {
                    targets.insert(path, row.size);
                }
            }
        }
        notes.push(format!(
            "发现 {} 份删除标记，已按当前索引和授权估算。无法读取或无效的标记及路径共 {} 项。",
            scan.tombstones.len(),
            invalid
        ));
    }
    for (path, size) in targets {
        deleted.add(&path, size);
    }
    Ok((deleted, review))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::index_row;
    use std::fs;

    fn fixture(kind: &str, mut options: Value) -> (tempfile::TempDir, Store, JobRow) {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        fs::create_dir(&source).unwrap();
        options["source"] = json!(source);
        let store = Store::open(&dir.path().join("test.db")).unwrap();
        let dest = store
            .insert_destination(
                "测试",
                "clouddrive2",
                r#"{"address":"http://127.0.0.1:1","root":"/disk"}"#,
                None,
            )
            .unwrap();
        let id = store
            .insert_job(
                "任务",
                true,
                kind,
                dest,
                "/disk",
                None,
                Some(2),
                &options.to_string(),
                None,
            )
            .unwrap();
        let job = store.get_job(id).unwrap().unwrap();
        (dir, store, job)
    }

    #[test]
    fn 按索引预览增改删并保护空目录和保留子树() {
        let (dir, store, job) = fixture("mirror", json!({"sync_delete":true}));
        let source = dir.path().join("source");
        for rel in ["gone", "change", "quantumark/config/x"] {
            store
                .upsert_file(&index_row(job.id, rel, 8, 1, &format!("/disk/{rel}")))
                .unwrap();
        }
        store
            .upsert_file(&index_row(job.id, "other", 9, 1, "/else/other"))
            .unwrap();
        assert_eq!(build(&store, &job, false).unwrap()["deleted"]["count"], 0);
        fs::write(source.join("added"), b"abc").unwrap();
        fs::write(source.join("change"), b"x").unwrap();
        fs::write(source.join(".qm-delete"), r#"["gone", "../escape"]"#).unwrap();
        let p = build(&store, &job, false).unwrap();
        assert_eq!(p["added"]["sample"], json!(["added"]));
        assert_eq!(p["modified"]["sample"], json!(["change"]));
        assert_eq!(p["upload_bytes"], 4);
        assert_eq!(p["deleted"]["sample"], json!(["gone"]));
        assert_eq!(p["deleted"]["bytes"], 8);
        assert_eq!(store.load_files(job.id).unwrap().len(), 4);
        assert!(source.join(".qm-delete").exists());
        assert!(store.list_runs(Some(job.id), 1).unwrap().is_empty());
    }

    #[test]
    fn 入站预览保留标记与账本并复用隔离和授权判断() {
        let (dir, store, job) = fixture(
            "mirror",
            json!({"delete_local":true,"inbound":{},"exclude":[]}),
        );
        let pc = dir.path().join("source/pc");
        fs::create_dir(&pc).unwrap();
        fs::write(pc.join("upload.part"), b"partial").unwrap();
        fs::write(pc.join(".qm-delete"), r#"["gone"]"#).unwrap();
        store
            .upsert_file(&index_row(job.id, "pc/gone", 8, 1, "/disk/pc/gone"))
            .unwrap();
        let p = build(&store, &job, false).unwrap();
        assert_eq!(p["deleted"]["count"], 0);
        assert_eq!(p["review"]["count"], 1);
        assert_eq!(p["deferred"]["count"], 1);
        assert_eq!(p["candidates"], 0);
        store
            .set_inbound_device_trusted(job.id, "pc", true)
            .unwrap();
        let p = build(&store, &job, false).unwrap();
        assert_eq!(p["deleted"]["bytes"], 8);
        assert!(pc.join(".qm-delete").exists());
        assert!(store.list_open_tombstones(job.id).unwrap().is_empty());
        assert!(
            store
                .get_setting(&format!("inbound_cursor_{}", job.id))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn 数据目录镜像复用排除规则且逻辑导出不连库() {
        let (dir, store, mut job) = fixture("mysql", json!({"mode":"mirror"}));
        fs::write(dir.path().join("source/ibtmp1"), b"tmp").unwrap();
        fs::write(dir.path().join("source/ibdata1"), b"data").unwrap();
        let p = build(&store, &job, false).unwrap();
        assert_eq!(p["added"]["sample"], json!(["ibdata1"]));
        job.options_json = json!({"mode":"dump","databases":["app"]}).to_string();
        store
            .add_archive(job.id, "/disk/app/old", 10, None)
            .unwrap();
        store
            .add_archive(job.id, "/disk/app/new", 20, None)
            .unwrap();
        let p = build(&store, &job, false).unwrap();
        assert_eq!(p["static_only"], true);
        assert_eq!(p["deleted"]["sample"], json!(["/disk/app/old"]));
        assert_eq!(store.list_archives(job.id).unwrap().len(), 2);
        job.options_json = json!({"mode":"dump"}).to_string();
        assert!(build(&store, &job, false).unwrap()["deleted"].is_null());
    }
}
