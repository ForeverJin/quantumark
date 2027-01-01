// 设备管理独立于任务 options 和云端清单。配置及设备凭据分别加密。
use super::*;

pub struct Managed {
    pub id: i64,
    pub job: i64,
    pub name: String,
    pub config: String,
    pub secret: Option<String>,
    pub seen: Option<i64>,
    pub awaiting_first_poll: bool,
}

impl Store {
    pub fn managed(&self, id: Option<i64>) -> Result<Vec<Managed>, String> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id,job_id,name,config,secret,seen,awaiting_first_poll
             FROM managed_devices WHERE ?1 IS NULL OR id=?1 ORDER BY id",
        ).map_err(|e| e.to_string())?;
        stmt.query_map([id], |r| {
            Ok(Managed {
                id: r.get(0)?,
                job: r.get(1)?,
                name: r.get(2)?,
                config: r.get(3)?,
                secret: r.get(4)?,
                seen: r.get(5)?,
                awaiting_first_poll: r.get(6)?,
            })
        })
        .and_then(|rows| rows.collect())
        .map_err(|e| e.to_string())
    }
    pub fn manage(&self, job: i64, name: &str, config: &str) -> Result<i64, String> {
        let mut c = self.lock();
        let tx = c.transaction().map_err(|e| e.to_string())?;
        let conflict:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM inbound_devices d JOIN jobs j ON j.id=d.job_id JOIN jobs p ON p.id=?1
 WHERE p.destination_id=j.destination_id AND p.remote_dir=j.remote_dir AND d.name=?2 COLLATE NOCASE AND (d.job_id<>?1 OR d.name<>?2))",params![job,name],|r|r.get(0)).map_err(|e|e.to_string())?;
        if conflict {
            return Err("此云端目录已有同名设备，请在原计划中管理".into());
        }
        tx.execute(
            "INSERT INTO managed_devices(job_id,name,config) VALUES(?1,?2,?3)",
            params![job, name, config],
        )
        .map_err(|_| "设备已存在或计划无效")?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT OR IGNORE INTO inbound_devices(job_id,name,created_at) VALUES(?1,?2,?3)",
            params![job, name, now()],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(id)
    }
    // 比较旧密文，避免覆盖并发编辑、撤销或迟到的回执。
    pub fn update_managed(
        &self,
        d: &Managed,
        config: &str,
        secret: Option<&str>,
    ) -> Result<(), String> {
        // 换钥保留设备最近的真实心跳。直接使用库中当前值，避免覆盖并发轮询。
        let changed = self.lock().execute(
            "UPDATE managed_devices SET config=?1,secret=?2,
                seen=CASE WHEN ?2 IS NULL OR secret IS NULL THEN NULL ELSE seen END,
                awaiting_first_poll=CASE WHEN ?2 IS NULL THEN 0
                    WHEN secret IS NOT ?2 THEN 1 ELSE awaiting_first_poll END
             WHERE id=?3 AND config=?4 AND secret IS ?5",
            params![config,secret,d.id,d.config,d.secret],
        ).map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err("设备已变更，请刷新后重试".into());
        }
        Ok(())
    }
    pub fn unmanage(&self, id: i64) -> Result<(), String> {
        self.lock()
            .execute("DELETE FROM managed_devices WHERE id=?1", [id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn heartbeat(&self, d: &Managed) -> Result<(), String> {
        if self
            .lock()
            .execute(
                "UPDATE managed_devices SET seen=?1,awaiting_first_poll=0 WHERE id=?2 AND secret=?3 AND config=?4",
                params![now(), d.id, d.secret, d.config],
            )
            .map_err(|e| e.to_string())?
            != 1
        {
            return Err("设备配置已变更".into());
        }
        Ok(())
    }
    // 仅返回已发布并核对正式名的转存文件摘要，索引重置或目的地路径改变后拒绝清理。
    pub fn transfer_hashes(
        &self,
        job: i64,
        remote_dir: &str,
        paths: &[(String, i64)],
    ) -> Result<Vec<Option<String>>, String> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT sha1 FROM files WHERE job_id=?1 AND rel=?2 AND size=?3 AND remote_path=?4 AND length(sha1)=40"
        ).map_err(|e| e.to_string())?;
        paths
            .iter()
            .map(|(rel, size)| {
                let remote = crate::destination::join_path(remote_dir, rel);
                stmt.query_row(params![job, rel, size, remote], |r| r.get(0))
                    .optional()
                    .map_err(|e| e.to_string())
            })
            .collect()
    }

    // 转存路径含不可复用的批次号。只查该文件，不向设备返回其它路径或错误详情。
    pub fn transfer_failure(&self, job: i64, rel: &str, size: i64) -> Result<Option<bool>, String> {
        self.lock()
            .query_row(
                "SELECT quarantined FROM inbound_failures WHERE job_id=?1 AND rel=?2 AND last_size=?3",
                params![job, rel, size],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("查询转存失败状态失败: {e}"))
    }

    pub fn folder_usage(&self, job: i64, prefix: &str) -> Result<i64, String> {
        self.lock()
            .query_row(
                "SELECT coalesce(sum(size),0) FROM files WHERE job_id=?1 AND rel>=?2 AND rel<?3",
                params![job, format!("{prefix}/"), format!("{prefix}0")],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())
    }
}
