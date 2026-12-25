//! 恢复演练只读已记录的对象，不枚举云端目录，不解包到工作目录，不执行 SQL。
use crate::{
    destination::{Destination, path_within_root, split_path},
    jobs::{
        RunAbort,
        mirror::is_safe_rel,
        pipeline::{SinkPipeline, StageSpec},
        restore::{TempKeyFile, is_archive_filename, is_sql_dump_filename},
    },
    model::{JobRow, MysqlOptions},
    store::Store,
};
use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub struct Sample {
    path: String,
    size: i64,
    relative: Option<String>,
}
impl Sample {
    pub fn encrypted(&self) -> bool {
        self.relative.is_none() && self.path.ends_with(".age")
    }
    pub fn size(&self) -> i64 {
        self.size
    }
}

pub fn samples(store: &Store, job: &JobRow) -> Result<Vec<Sample>, String> {
    let mode = if job.kind == "mysql" {
        serde_json::from_str::<MysqlOptions>(&job.options_json)
            .map_err(|_| "任务配置无效")?
            .mode
    } else {
        job.kind.clone()
    };
    let mode = mode.trim().to_ascii_lowercase();
    let mut samples = Vec::new();
    if mode == "mirror" {
        if let Some((path, size, rel)) = store.drill_sample(job.id)? {
            samples.push(Sample {
                path,
                size,
                relative: Some(rel),
            });
        }
    } else {
        let mut groups = HashSet::new();
        for row in store.list_archives(job.id)? {
            let (dir, name) = split_path(&row.remote_path);
            let matches = if mode == "archive" {
                is_archive_filename(&name)
            } else {
                is_sql_dump_filename(&name)
            };
            if matches && groups.insert(dir) {
                samples.push(Sample {
                    path: row.remote_path,
                    size: row.size,
                    relative: None,
                });
                if mode == "archive" {
                    break;
                }
            }
        }
    }
    Ok(samples)
}

async fn check(
    dest: &dyn Destination,
    s: &Sample,
    key: Option<&TempKeyFile>,
    cancel: Arc<AtomicBool>,
) -> Result<(), RunAbort> {
    let mut stages = vec![];
    if s.encrypted() {
        let key = key.ok_or_else(|| RunAbort::Error("加密备份需要本次演练的 age 私钥".into()))?;
        stages.push(StageSpec::new(
            "age",
            vec![
                "-d".into(),
                "-i".into(),
                key.path().to_string_lossy().into_owned(),
            ],
        ));
    }
    if s.relative.is_none() {
        if is_archive_filename(&s.path) {
            stages.push(StageSpec::new("zstd", vec!["-dc".into()]));
            stages.push(StageSpec::new("tar", vec!["-itf".into(), "-".into()]));
        } else {
            stages.push(StageSpec::new("zstd", vec!["-t".into()]));
        }
    }
    let mut pipeline = if stages.is_empty() {
        None
    } else {
        Some(SinkPipeline::start(stages).map_err(|_| RunAbort::Error("无法启动演练工具".into()))?)
    };
    let writer = match pipeline.as_mut() {
        Some(p) => p.take_writer(),
        None => Box::new(tokio::io::sink()),
    };
    let result = dest
        .download(&s.path, writer, Arc::default(), cancel.clone())
        .await;
    let bytes = match result {
        Err(e) if e.abort_run() => return Err(RunAbort::RiskControl("演练回读触发风控".into())),
        _ if cancel.load(Ordering::Relaxed) => return Err(RunAbort::Cancelled),
        Err(_) => {
            return Err(RunAbort::Error(
                "回读失败，请检查云端文件、读取权限及解密密钥".into(),
            ));
        }
        Ok(n) => n,
    };
    if bytes != s.size as u64 {
        return Err(RunAbort::Error("回读大小与索引不符".into()));
    }
    if let Some(p) = pipeline {
        p.finish()
            .await
            .map_err(|_| RunAbort::Error("解密、解压或归档目录校验失败".into()))?;
    }
    Ok(())
}

pub async fn run(
    store: &Store,
    job: &JobRow,
    root: &str,
    dest: &dyn Destination,
    identity: &str,
    cancel: Arc<AtomicBool>,
) -> Result<String, RunAbort> {
    let items = samples(store, job).map_err(RunAbort::Error)?;
    if items.is_empty() {
        return Err(RunAbort::Error("尚无可演练的备份".into()));
    }
    let key = if items.iter().any(Sample::encrypted) {
        if identity.trim().is_empty() {
            return Err(RunAbort::Error("请手动提供 age 私钥演练加密备份".into()));
        }
        Some(
            TempKeyFile::create(identity)
                .map_err(|_| RunAbort::Error("无法创建演练临时密钥".into()))?,
        )
    } else {
        None
    };
    for s in &items {
        if cancel.load(Ordering::Relaxed) {
            return Err(RunAbort::Cancelled);
        }
        if !path_within_root(&s.path, root)
            || !path_within_root(&s.path, &job.remote_dir)
            || !is_safe_rel(s.path.trim_start_matches('/'))
            || crate::manifest::is_reserved_path(root, &s.path)
            || s.size < 0
        {
            return Err(RunAbort::Error("演练对象不在有效备份范围内".into()));
        }
        check(dest, s, key.as_ref(), cancel.clone()).await?;
        if let Some(rel) = &s.relative {
            store.advance_drill(job.id, rel).map_err(RunAbort::Error)?;
        }
    }
    Ok(format!(
        "通过 · 回读 {} 个文件，共 {} 字节",
        items.len(),
        items.iter().map(|s| s.size as u64).sum::<u64>()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::fake::FakeDest;
    #[tokio::test]
    async fn 回读归档与转储并拒绝损坏的压缩包() {
        use std::process::Command;
        if !crate::jobs::pipeline::program_available("zstd").await
            || !crate::jobs::pipeline::program_available("tar").await
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("demo.sql"), "SELECT 1;").unwrap();
        assert!(
            Command::new("tar")
                .current_dir(dir.path())
                .args(["-cf", "demo.tar", "demo.sql"])
                .status()
                .unwrap()
                .success()
        );
        let d = FakeDest::new();
        for name in ["demo.tar", "demo.sql"] {
            let data = Command::new("zstd")
                .current_dir(dir.path())
                .args(["-cq", name])
                .output()
                .unwrap();
            assert!(data.status.success());
            let mut s = Sample {
                path: format!("/dir/{name}.zst"),
                size: data.stdout.len() as i64,
                relative: None,
            };
            d.put(&s.path, &data.stdout);
            check(&d, &s, None, Arc::default()).await.unwrap();
            let damaged = &data.stdout[..data.stdout.len() / 2];
            s.size = damaged.len() as i64;
            d.put(&s.path, damaged);
            assert!(check(&d, &s, None, Arc::default()).await.is_err());
        }
    }
    #[tokio::test]
    async fn 镜像演练只读且能识别异常与风控() {
        let d = FakeDest::new();
        d.put("/dir/file", b"abc");
        let mut s = Sample {
            path: "/dir/file".into(),
            size: 3,
            relative: Some("file".into()),
        };
        check(&d, &s, None, Arc::default()).await.unwrap();
        s.size = 2;
        assert!(check(&d, &s, None, Arc::default()).await.is_err());
        *d.risk_on.lock().unwrap() = Some("file".into());
        assert!(matches!(
            check(&d, &s, None, Arc::default()).await,
            Err(RunAbort::RiskControl(_))
        ));
        assert_eq!(
            (d.list_count(), d.delete_count(), d.upload_count()),
            (0, 0, 0)
        );
    }
}
