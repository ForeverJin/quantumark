// 设备管理独立于任务 options 和云端清单。配置及设备凭据分别加密。
use super::*;

pub struct Managed {
    pub id: i64,
    pub job: i64,
    pub name: String,
    pub config: String,
    pub secret: Option<String>,
    pub seen: Option<i64>,
}

impl Store {
    pub fn managed(&self, id: Option<i64>) -> Result<Vec<Managed>, String> {
        let conn = self.lock();
        let mut stmt=conn.prepare("SELECT id,job_id,name,config,secret,seen FROM managed_devices WHERE ?1 IS NULL OR id=?1 ORDER BY id").map_err(|e|e.to_string())?;
        stmt.query_map([id], |r| {
            Ok(Managed {
                id: r.get(0)?,
                job: r.get(1)?,
                name: r.get(2)?,
                config: r.get(3)?,
                secret: r.get(4)?,
                seen: r.get(5)?,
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
        let changed=self.lock().execute("UPDATE managed_devices SET config=?1,secret=?2,seen=CASE WHEN secret IS ?2 THEN seen ELSE NULL END WHERE id=?3 AND config=?4 AND secret IS ?5",params![config,secret,d.id,d.config,d.secret]).map_err(|e|e.to_string())?;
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
                "UPDATE managed_devices SET seen=?1 WHERE id=?2 AND secret=?3 AND config=?4",
                params![now(), d.id, d.secret, d.config],
            )
            .map_err(|e| e.to_string())?
            != 1
        {
            return Err("设备配置已变更".into());
        }
        Ok(())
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
