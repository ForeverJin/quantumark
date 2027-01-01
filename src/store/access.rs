// 开放接口的授权和任务归属只保存在本机，不随云端清单迁移。
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    History,
    Pair,
    Backup,
    Transfer,
    Schedule,
    Remove,
    Upload,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloudBrowse {
    pub destination_id: i64,
    pub roots: BTreeSet<String>,
    // 历史密钥只允许浏览，下载必须显式授予。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub download: bool,
    // 独立于受管设备的 Upload（运行 NAS 计划），不继承浏览范围。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub upload_roots: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overwrite: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum Grant {
    Managed {
        device_ids: BTreeSet<i64>,
        #[serde(default)]
        permissions: BTreeSet<Permission>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cloud: Option<CloudBrowse>,
    },
    Local {
        root: String,
        device: String,
        destination_id: i64,
    },
    Device {
        device: String,
        destination_id: i64,
    },
    Task {
        job_id: i64,
    },
}

#[derive(Clone, Serialize)]
pub struct AccessKey {
    pub id: i64,
    pub name: String,
    pub grant: Grant,
    pub can_run: bool,
    pub suffix: String,
    pub last_used: Option<i64>,
    pub created_at: i64,
    #[serde(skip)]
    pub secret: String,
}

impl AccessKey {
    pub fn permits(&self, permission: Permission) -> bool {
        matches!(&self.grant, Grant::Managed {permissions, ..} if permissions.contains(&permission))
    }
}

fn read_key(row: &rusqlite::Row<'_>) -> rusqlite::Result<AccessKey> {
    let raw: String = row.get("grant_json")?;
    Ok(AccessKey {
        id: row.get("id")?,
        name: row.get("name")?,
        grant: serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        can_run: row.get("can_run")?,
        suffix: row.get("suffix")?,
        last_used: row.get("last_used")?,
        created_at: row.get("created_at")?,
        secret: row.get("secret")?,
    })
}

impl Store {
    pub fn add_access_key(
        &self,
        name: &str,
        grant: &Grant,
        can_run: bool,
        secret: &str,
        suffix: &str,
    ) -> Result<i64, String> {
        let policy = serde_json::to_string(grant).map_err(|_| "授权配置无效")?;
        let conn = self.lock();
        conn.execute(
            "INSERT INTO api_keys(name, grant_json, can_run, secret, suffix, created_at)
                      VALUES(?1,?2,?3,?4,?5,?6)",
            params![name, policy, can_run, secret, suffix, now()],
        )
        .map_err(|_| "保存密钥失败，请检查名称是否重复")?;
        Ok(conn.last_insert_rowid())
    }

    pub fn access_keys(&self) -> Result<Vec<AccessKey>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT * FROM api_keys WHERE secret IS NOT NULL ORDER BY id DESC")
            .map_err(|_| "查询密钥失败")?;
        stmt.query_map([], read_key)
            .and_then(|r| r.collect())
            .map_err(|_| "读取密钥失败".into())
    }

    pub fn access_key(&self, id: i64) -> Option<AccessKey> {
        self.lock()
            .query_row(
                "SELECT * FROM api_keys WHERE id=?1 AND secret IS NOT NULL",
                [id],
                read_key,
            )
            .ok()
    }

    pub fn touch_access_key(&self, id: i64) {
        let _ = self.lock().execute(
            "UPDATE api_keys SET last_used=?2 WHERE id=?1 AND (last_used IS NULL OR last_used<?2)",
            params![id, now()],
        );
    }

    pub fn revoke_access_key(&self, id: i64) -> Result<(), String> {
        self.lock()
            .execute("UPDATE api_keys SET secret=NULL WHERE id=?1", [id])
            .map_err(|_| "撤销失败")?;
        Ok(())
    }

    pub fn api_bindings(&self, key: i64) -> Result<BTreeMap<i64, String>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT job_id,external_id FROM api_tasks WHERE key_id=?1")
            .map_err(|_| "查询任务归属失败")?;
        stmt.query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))
            .and_then(|r| r.collect())
            .map_err(|_| "读取任务归属失败".into())
    }

    pub fn api_task_names(&self) -> Result<BTreeMap<i64, String>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT t.job_id,k.name FROM api_tasks t JOIN api_keys k ON k.id=t.key_id")
            .map_err(|_| "查询任务来源失败")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .and_then(|r| r.collect())
            .map_err(|_| "读取任务来源失败".into())
    }

    /// 撤销访问权不改变已创建任务的执行限制。
    pub fn api_grant(&self, job: i64) -> Result<Option<Grant>, String> {
        let raw: Option<String> = self.lock().query_row(
            "SELECT grant_json FROM api_tasks t JOIN api_keys k ON k.id=t.key_id WHERE t.job_id=?1",
            [job],|r|r.get(0)).optional().map_err(|_|"读取任务授权失败")?;
        raw.map(|s| serde_json::from_str(&s).map_err(|_| "任务授权损坏".into()))
            .transpose()
    }

    pub fn check_api_source(&self, job: &JobRow, data: &Path) -> Result<(), String> {
        let Some(grant) = self.api_grant(job.id)? else {
            return Ok(());
        };
        let opts: serde_json::Value =
            serde_json::from_str(&job.options_json).map_err(|_| "任务配置损坏")?;
        let source = opts["source"].as_str().ok_or("任务源目录无效")?;
        match grant {
            Grant::Local {
                root,
                destination_id,
                ..
            } => {
                if job.destination_id != destination_id
                    || !opts["inbound"].is_null()
                    || opts["delete_local"] == true
                    || opts["sync_delete"] == true
                    || scoped_source(&root, source, data)? != source
                {
                    return Err("当前任务超出原应用的授权范围".into());
                }
            }
            Grant::Device { destination_id, .. } => {
                let base = self.inbound_source().ok_or("未设置中转目录")?;
                let dir = Path::new(source);
                if job.destination_id != destination_id
                    || opts["inbound"].is_null()
                    || dir.parent() != Some(Path::new(&base.path))
                    || dir.is_symlink()
                {
                    return Err("设备任务超出中转范围".into());
                }
            }
            Grant::Task { .. } | Grant::Managed { .. } => return Err("授权类型无效".into()),
        }
        Ok(())
    }

    /// 注册和绑定同一事务完成，重复请求不能创建无归属的任务。更新不切换源、目的地或任务类型。
    pub fn save_api_task(
        &self,
        access: &AccessKey,
        external: &str,
        job: &JobRow,
        existing: Option<i64>,
    ) -> Result<i64, String> {
        let key = access.id;
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(|_| "注册事务失败")?;
        let active: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM api_keys WHERE id=?1 AND secret IS NOT NULL)",
                [key],
                |r| r.get(0),
            )
            .map_err(|_| "授权不可用")?;
        if !active {
            return Err("密钥已撤销".into());
        }
        let id = if let Some(id) = existing {
            let n=tx.execute("UPDATE jobs SET name=?1,cron=?2,keep=?3,updated_at=?4
                WHERE id=?5 AND kind=?6 AND destination_id=?7 AND remote_dir=?8 AND options=?9
                AND EXISTS(SELECT 1 FROM api_tasks WHERE job_id=?5 AND key_id=?10 AND external_id=?11)",
                params![job.name,job.cron,job.keep,now(),id,job.kind,job.destination_id,job.remote_dir,job.options_json,key,external])
                .map_err(|_|"更新失败，请检查任务名称")?;
            if n != 1 {
                return Err("已有任务的类型、路径或参数不同，请使用新的外部标识".into());
            }
            id
        } else {
            let count: i64 = tx
                .query_row(
                    "SELECT count(*) FROM api_tasks WHERE key_id=?1",
                    [key],
                    |r| r.get(0),
                )
                .map_err(|_| "查询任务数量失败")?;
            if count >= 100 {
                return Err("此密钥已达到 100 个任务的上限".into());
            }
            tx.execute("INSERT INTO jobs(name,enabled,kind,destination_id,remote_dir,cron,keep,options,created_at,updated_at)
                VALUES(?1,1,?2,?3,?4,?5,?6,?7,?8,?8)",params![job.name,job.kind,job.destination_id,job.remote_dir,job.cron,job.keep,job.options_json,now()])
                .map_err(|_|"创建失败，请检查名称及目的地")?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO api_tasks(job_id,key_id,external_id) VALUES(?1,?2,?3)",
                params![id, key, external],
            )
            .map_err(|_| "外部标识已存在")?;
            if let Grant::Device { device, .. } = &access.grant {
                let used: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM inbound_devices d JOIN jobs j ON j.id=d.job_id
                    WHERE j.destination_id=?1 AND j.remote_dir=?2 AND d.name=?3 COLLATE NOCASE)",
                        params![job.destination_id, job.remote_dir, device],
                        |r| r.get(0),
                    )
                    .map_err(|_| "检查设备名失败")?;
                if used {
                    return Err("同一云端目录已有该设备，请更换设备名".into());
                }
                tx.execute(
                    "INSERT INTO inbound_devices(job_id,name,created_at) VALUES(?1,?2,?3)",
                    params![id, device, now()],
                )
                .map_err(|_| "设备登记失败")?;
            }
            id
        };
        tx.commit().map_err(|_| "保存任务失败")?;
        Ok(id)
    }

    pub fn api_run_id(&self, job: i64, trigger: &str) -> Result<Option<i64>, String> {
        self.lock()
            .query_row(
                "SELECT id FROM runs WHERE job_id=?1 AND trigger=?2 ORDER BY id DESC LIMIT 1",
                params![job, trigger],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| "查询运行状态失败".into())
    }
}

/// 接收 NAS 绝对路径，Docker 内统一经过 /host；禁止符号链接和系统、状态目录。
pub fn local_path(raw: &str, data: &std::path::Path) -> Result<String, String> {
    let path = Path::new(raw);
    if !path.is_absolute()
        || raw.len() > 2048
        || raw.contains(['\\', '\0'])
        || raw.chars().any(char::is_control)
        || raw.split('/').any(|s| matches!(s, "." | ".."))
    {
        return Err("请填写 NAS 上的绝对目录，不能含相对路径段".into());
    }
    let host = Path::new("/host");
    let relative = path
        .strip_prefix(host)
        .unwrap_or_else(|_| path.strip_prefix("/").unwrap());
    let native = Path::new("/").join(relative);
    if relative.components().count() < 2
        || [
            "proc",
            "sys",
            "dev",
            "run",
            "etc",
            "root",
            "boot",
            "data",
            "var/lib/docker",
            "var/run",
        ]
        .iter()
        .any(|p| relative.starts_with(p))
    {
        return Err("不能授权系统目录或整个存储空间".into());
    }
    let real = if host.is_dir() {
        host.join(relative)
    } else {
        native.clone()
    };
    if !real.is_dir() || real.canonicalize().ok().as_ref() != Some(&real) {
        return Err("授权范围内的目录不存在、不可访问或包含符号链接".into());
    }
    let state = data.canonicalize().map_err(|_| "无法确认数据目录")?;
    let overlap = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    if overlap(&real, &state) || overlap(&native, &state) {
        return Err("不能授权 QuantumArk 的数据目录或其上级目录".into());
    }
    // Docker 的 /data 可能同时经 /host 暴露，核对其在宿主机上的挂载源。
    if host.is_dir() {
        let mounts =
            std::fs::read_to_string("/proc/self/mountinfo").map_err(|_| "无法确认数据挂载位置")?;
        for line in mounts.lines() {
            let mut parts = line.split_whitespace().skip(3);
            if let (Some(root), Some(point)) = (parts.next(), parts.next())
                && Path::new(point) == state
            {
                let src = root.replace("\\040", " ").replace("\\134", "\\");
                if overlap(&native, Path::new(&src)) {
                    return Err("授权目录与应用数据挂载重叠".into());
                }
            }
        }
    }
    Ok(real.to_string_lossy().into_owned())
}

pub fn scoped_source(root: &str, source: &str, data: &Path) -> Result<String, String> {
    let base = local_path(root, data)?;
    let source = if source.starts_with('/') {
        source.to_owned()
    } else {
        format!("{base}/{source}")
    };
    if source.trim().is_empty()
        || !Path::new(&source).starts_with(&base)
            && !Path::new(&format!("/host{source}")).starts_with(&base)
    {
        return Err("源目录超出授权范围".into());
    }
    let source = local_path(&source, data)?;
    if !Path::new(&source).starts_with(&base) {
        return Err("源目录超出授权范围".into());
    }
    Ok(source)
}
