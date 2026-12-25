//! 会话、健康汇总与演练计划。统计只读本地数据库。
use super::*;
use serde_json::{Value, json};
fn err(e: rusqlite::Error) -> String {
    format!("存储运维配置失败：{e}")
}

impl Store {
    // 校验原哈希和写会话在同一事务内，避免改密期间完成的旧登录重新生效。
    pub fn put_session(
        &self,
        token: &str,
        csrf: &str,
        device: &str,
        hash: &str,
    ) -> Result<(), String> {
        let changed = self
            .lock()
            .execute(
                "INSERT INTO sessions(token,csrf,last_seen,device) SELECT ?1,?2,?3,?4 WHERE EXISTS
             (SELECT 1 FROM settings WHERE key='admin_password_hash' AND value=?5)",
                params![token, csrf, now(), device, hash],
            )
            .map_err(err)?;
        if changed == 0 {
            return Err("密码已变更，请重新登录".into());
        }
        Ok(())
    }

    pub fn replace_password(
        &self,
        expected: Option<&str>,
        new_hash: &str,
        keep: Option<&str>,
    ) -> Result<(), String> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(err)?;
        if let Some(old) = expected {
            let current: Option<String> = tx
                .query_row(
                    "SELECT value FROM settings WHERE key='admin_password_hash'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(err)?;
            if current.as_deref().unwrap_or("") != old {
                return Err("密码已变更，请重新登录".into());
            }
        }
        tx.execute("INSERT OR REPLACE INTO settings(key,value) VALUES('admin_password_hash',?1),('setup_code','')",[new_hash]).map_err(err)?;
        tx.execute("DELETE FROM sessions WHERE token IS NOT ?1", [keep])
            .map_err(err)?;
        tx.commit().map_err(err)
    }

    pub fn sessions(&self, current: &str, cutoff: i64) -> Result<Vec<(String, i64, bool)>, String> {
        let conn = self.lock();
        let mut q=conn.prepare("SELECT device,last_seen,token=?1 AS here FROM sessions WHERE last_seen>=?2 ORDER BY here DESC,last_seen DESC").map_err(err)?;
        q.query_map(params![current, cutoff], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(err)?
        .collect::<Result<_, _>>()
        .map_err(err)
    }
    pub fn sign_out_others(&self, token: &str) -> Result<usize, String> {
        self.lock().execute("DELETE FROM sessions WHERE token<>?1 AND EXISTS(SELECT 1 FROM sessions WHERE token=?1)",[token]).map_err(err)
    }
    pub fn success_times(&self) -> Result<BTreeMap<i64, i64>, String> {
        let conn = self.lock();
        let mut q=conn.prepare("SELECT j.id, (SELECT max(finished_at) FROM runs WHERE job_id=j.id AND status='success') FROM jobs j").map_err(err)?;
        let rows = q
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
            })
            .map_err(err)?;
        let mut map = BTreeMap::new();
        for row in rows {
            if let (id, Some(at)) = row.map_err(err)? {
                map.insert(id, at);
            }
        }
        Ok(map)
    }
    pub fn trend(&self) -> Result<Vec<Value>, String> {
        let today = chrono::Local::now().date_naive();
        let conn = self.lock();
        let mut q=conn.prepare("SELECT date(finished_at,'unixepoch','localtime'),sum(status='success'),
        sum(status IN ('failed','partial')),total(CASE WHEN json_valid(stats) THEN json_extract(stats,'$.uploaded_bytes') ELSE 0 END)
        FROM runs WHERE finished_at>=?1 GROUP BY 1").map_err(err)?;
        let rows = q
            .query_map([now() - 8 * 86400], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, f64>(3)? as u64,
                    ),
                ))
            })
            .map_err(err)?;
        let map = rows.collect::<Result<BTreeMap<_, _>, _>>().map_err(err)?;
        Ok((0..7).rev().map(|offset|{
            let date=(today-chrono::Days::new(offset)).to_string();
            let(success,failed,uploaded_bytes)=map.get(&date).copied().unwrap_or_default();
            json!({"date":date,"success":success,"failed":failed,"uploaded_bytes":uploaded_bytes})
        }).collect())
    }
    pub fn health_days(&self) -> i64 {
        self.get_setting("health_days")
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(7)
            .clamp(1, 365)
    }
    pub fn alerts_secret(&self) -> Result<Option<String>, String> {
        self.lock()
            .query_row("SELECT secret FROM alerts WHERE id=1", [], |r| r.get(0))
            .optional()
            .map_err(err)
    }
    pub fn save_alerts(&self, days: i64, secret: Option<&str>) -> Result<(), String> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(err)?;
        tx.execute(
            "INSERT OR REPLACE INTO settings(key,value) VALUES('health_days',?1)",
            [days.to_string()],
        )
        .map_err(err)?;
        if let Some(s) = secret {
            tx.execute("INSERT OR REPLACE INTO alerts(id,secret) VALUES(1,?1)", [s])
                .map_err(err)?;
        } else {
            tx.execute("DELETE FROM alerts", []).map_err(err)?;
        }
        tx.commit().map_err(err)
    }

    pub fn drill_status(
        &self,
        id: i64,
    ) -> Result<(i64, Option<i64>, Option<i64>, Option<String>), String> {
        Ok(self
            .lock()
            .query_row(
                "SELECT days,next_at,finished_at,result FROM drills WHERE job_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(err)?
            .unwrap_or_default())
    }
    pub fn plan_drill(&self, id: i64, days: i64) -> Result<(), String> {
        if !(0..=365).contains(&days) {
            return Err("演练间隔应为 0 至 365 天".into());
        }
        self.lock()
            .execute(
                "INSERT INTO drills(job_id,days,next_at) VALUES(?1,?2,?3)
        ON CONFLICT(job_id) DO UPDATE SET days=excluded.days,next_at=excluded.next_at",
                params![id, days, (days > 0).then(|| now() + days * 86400)],
            )
            .map_err(err)?;
        Ok(())
    }
    pub fn due_drills(&self) -> Result<Vec<i64>, String> {
        let conn = self.lock();
        let mut q=conn.prepare("SELECT job_id FROM drills JOIN jobs ON jobs.id=job_id WHERE jobs.enabled=1 AND days>0 AND next_at<=?1 ORDER BY next_at").map_err(err)?;
        q.query_map([now()], |r| r.get(0))
            .map_err(err)?
            .collect::<Result<_, _>>()
            .map_err(err)
    }
    pub fn finish_drill(&self, id: i64, result: &str, scheduled: bool) -> Result<(), String> {
        self.lock().execute("INSERT INTO drills(job_id,finished_at,result) VALUES(?1,?2,?3) ON CONFLICT(job_id) DO UPDATE SET
        finished_at=?2,result=?3,next_at=CASE WHEN ?4 AND days>0 THEN ?2+days*86400 ELSE next_at END",params![id,now(),result,scheduled]).map_err(err)?;
        Ok(())
    }
    pub fn advance_drill(&self, id: i64, rel: &str) -> Result<(), String> {
        self.lock()
            .execute(
                "INSERT INTO drills(job_id,cursor) VALUES(?1,?2)
            ON CONFLICT(job_id) DO UPDATE SET cursor=excluded.cursor",
                params![id, rel],
            )
            .map_err(err)?;
        Ok(())
    }
    pub fn drill_sample(&self, id: i64) -> Result<Option<(String, i64, String)>, String> {
        // 按主键轮换抽样，不读取整张镜像索引。
        let conn = self.lock();
        let cursor: Option<String> = conn
            .query_row("SELECT cursor FROM drills WHERE job_id=?1", [id], |r| {
                r.get(0)
            })
            .optional()
            .map_err(err)?
            .flatten();
        let mut q = conn
            .prepare(
                "SELECT remote_path,size,rel FROM files
            WHERE job_id=?1 AND rel>?2 ORDER BY rel LIMIT 1",
            )
            .map_err(err)?;
        for after in cursor.as_deref().into_iter().chain([""]) {
            if let Some(row) = q
                .query_row(params![id, after], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()
                .map_err(err)?
            {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn 改密与登录设备() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        s.replace_password(Some(""), "a", None).unwrap();
        s.put_session("one", "1", "电脑", "a").unwrap();
        s.put_session("two", "2", "手机", "a").unwrap();
        assert_eq!(s.sessions("one", 0).unwrap().len(), 2);
        assert_eq!(s.sign_out_others("one").unwrap(), 1);
        s.replace_password(Some("a"), "b", Some("one")).unwrap();
        assert!(s.get_session("one").unwrap().is_some());
        assert!(s.put_session("late", "3", "旧登录", "a").is_err());
        s.replace_password(None, "c", None).unwrap();
        assert!(s.sessions("one", 0).unwrap().is_empty());
    }
    #[test]
    fn 演练不抢占备份且按相对路径轮换() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        let dest = s
            .insert_destination("d", "clouddrive2", "{}", None)
            .unwrap();
        let id = s
            .insert_job("j", true, "mirror", dest, "/remote", None, None, "{}", None)
            .unwrap();
        for rel in ["a", "b"] {
            s.upsert_file(&FileRow {
                job_id: id,
                rel: rel.into(),
                size: 1,
                mtime_ns: 0,
                sha1: None,
                remote_path: format!("/remote/{rel}"),
                updated_at: now(),
            })
            .unwrap();
        }
        s.plan_drill(id, 7).unwrap();
        assert!(s.due_drills().unwrap().is_empty());
        s.lock().execute("UPDATE drills SET next_at=0", []).unwrap();
        assert_eq!(s.due_drills().unwrap(), vec![id]);
        for name in ["a", "b", "a"] {
            let (_, _, rel) = s.drill_sample(id).unwrap().unwrap();
            assert_eq!(name, rel);
            s.advance_drill(id, &rel).unwrap();
        }
        s.finish_drill(id, "通过", true).unwrap();
        assert!(s.due_drills().unwrap().is_empty());
        s.plan_drill(id, 0).unwrap();
        assert_eq!(s.drill_status(id).unwrap().1, None);
    }

    #[test]
    fn 七日趋势含空白日期() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        let id = s.start_run(42, "manual", "").unwrap();
        s.finish_run(
            id,
            "partial",
            &RunStats {
                uploaded_bytes: 123,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let t = s.trend().unwrap();
        assert_eq!(t.len(), 7);
        assert_eq!(t[6]["failed"], 1);
        assert_eq!(t[6]["uploaded_bytes"], 123);
    }
}
