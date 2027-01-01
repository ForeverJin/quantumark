// SQLite 存储层。
//
// 设计说明：
//   - 单连接 + std Mutex，所有调用都在 spawn_blocking 里跑（见调用方），
//     写法简单、不给 SQLite 并发添乱。
//   - 迁移用「CREATE TABLE IF NOT EXISTS + PRAGMA user_version」，够用了。
//   - 索引表 files 是「115 上有什么」的唯一事实来源：为了不触发 115 列目录配额，
//     除首次认领外不扫描远端目录。

pub mod access;
pub mod devices;
mod operations;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};

use crate::model::{
    ArchiveRow, DestinationRow, FileRow, InboundDeviceRow, InboundFailureRow, InboundTombstoneRow,
    JobRow, PendingRow, Policy, RestoreRow, RestoreStats, RunRow, RunStats,
};

fn row_to_tombstone(r: &rusqlite::Row<'_>) -> rusqlite::Result<InboundTombstoneRow> {
    Ok(InboundTombstoneRow {
        id: r.get(0)?,
        job_id: r.get(1)?,
        rel: r.get(2)?,
        device: r.get(3)?,
        marker_path: r.get(4)?,
        source: r.get(5)?,
        status: r.get(6)?,
        reason: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

/// 设备名对应的（文件数，字节数）。仅缓存索引汇总，读写都先持有连接锁。
type DeviceUsage = BTreeMap<String, (u64, u64)>;

pub struct ArchiveUsage {
    pub latest: Option<(i64, RunStats)>,
    pub files: i64,
    pub bytes: i64,
}

pub struct Store {
    device_usage: Mutex<BTreeMap<i64, DeviceUsage>>,
    mirror_usage: Mutex<BTreeMap<i64, (i64, i64)>>,
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("创建数据目录 {} 失败: {e}", dir.display()))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("打开数据库失败: {e}"))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             PRAGMA busy_timeout=5000;",
        )
        .map_err(|e| format!("设置数据库参数失败: {e}"))?;

        let store = Store {
            conn: Mutex::new(conn),
            device_usage: Mutex::default(),
            mirror_usage: Mutex::default(),
        };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<(), String> {
        let conn = self.lock();
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS alerts (
                id INTEGER PRIMARY KEY CHECK(id=1),
                secret TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS drills (
                job_id INTEGER PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
                days INTEGER NOT NULL DEFAULT 0,
                next_at INTEGER,
                cursor TEXT,
                finished_at INTEGER,
                result TEXT
            );
            CREATE TABLE IF NOT EXISTS settings (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS destinations (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                name       TEXT NOT NULL UNIQUE,
                kind       TEXT NOT NULL,
                config     TEXT NOT NULL,
                secret     TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS jobs (
                id             INTEGER PRIMARY KEY AUTOINCREMENT,
                name           TEXT NOT NULL UNIQUE,
                enabled        INTEGER NOT NULL DEFAULT 1,
                kind           TEXT NOT NULL,
                destination_id INTEGER NOT NULL,
                remote_dir     TEXT NOT NULL,
                cron           TEXT,
                keep           INTEGER,
                options        TEXT NOT NULL,
                secret         TEXT,
                created_at     INTEGER NOT NULL,
                updated_at     INTEGER NOT NULL,
                FOREIGN KEY (destination_id) REFERENCES destinations(id)
            );

            CREATE TABLE IF NOT EXISTS managed_devices (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id INTEGER NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
                name TEXT NOT NULL COLLATE NOCASE,
                config TEXT NOT NULL,
                secret TEXT,
                seen INTEGER,
                awaiting_first_poll INTEGER NOT NULL DEFAULT 0,
                UNIQUE(job_id,name)
            );

            CREATE TABLE IF NOT EXISTS api_keys (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                grant_json TEXT NOT NULL,
                can_run INTEGER NOT NULL,
                secret TEXT,
                suffix TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                last_used INTEGER
            );
            CREATE UNIQUE INDEX IF NOT EXISTS api_active_names ON api_keys(name) WHERE secret IS NOT NULL;
            CREATE TABLE IF NOT EXISTS api_tasks (
                job_id INTEGER PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
                key_id INTEGER NOT NULL REFERENCES api_keys(id),
                external_id TEXT NOT NULL COLLATE NOCASE,
                UNIQUE(key_id, external_id)
            );

            CREATE TABLE IF NOT EXISTS runs (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      INTEGER NOT NULL,
                trigger     TEXT NOT NULL,
                status      TEXT NOT NULL,
                started_at  INTEGER NOT NULL,
                finished_at INTEGER,
                stats       TEXT,
                error       TEXT,
                log_path    TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_runs_finished ON runs(finished_at);
            CREATE INDEX IF NOT EXISTS idx_runs_success ON runs(job_id,finished_at DESC) WHERE status='success';
            CREATE INDEX IF NOT EXISTS idx_runs_job ON runs(job_id, id DESC);

            CREATE TABLE IF NOT EXISTS files (
                job_id      INTEGER NOT NULL,
                rel         TEXT NOT NULL,
                size        INTEGER NOT NULL,
                mtime_ns    INTEGER NOT NULL,
                sha1        TEXT,
                remote_path TEXT NOT NULL,
                updated_at  INTEGER NOT NULL,
                PRIMARY KEY (job_id, rel)
            );

            CREATE TABLE IF NOT EXISTS pending_uploads (
                id               INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id           INTEGER NOT NULL,
                remote_temp_path TEXT NOT NULL,
                created_at       INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS archives (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      INTEGER NOT NULL,
                remote_path TEXT NOT NULL UNIQUE,
                size        INTEGER NOT NULL,
                sha1        TEXT,
                created_at  INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_archives_job ON archives(job_id, id DESC);

            -- 网页登录会话：存库，容器重启后不用重新登录
            CREATE TABLE IF NOT EXISTS sessions (
                token     TEXT PRIMARY KEY,
                csrf      TEXT NOT NULL,
                last_seen INTEGER NOT NULL
            );

            -- 已确认存在的远端目录，避免重启后为每个目录再查一次（列的每一次查询都算配额）
            CREATE TABLE IF NOT EXISTS remote_dirs (
                job_id INTEGER NOT NULL,
                path   TEXT NOT NULL,
                PRIMARY KEY (job_id, path)
            );

            -- 灾难恢复运行记录（只保存脱敏摘要，绝不落盘任何密码、令牌或私钥）
            CREATE TABLE IF NOT EXISTS restores (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                status      TEXT NOT NULL,
                summary     TEXT NOT NULL,
                started_at  INTEGER NOT NULL,
                finished_at INTEGER,
                stats       TEXT,
                error       TEXT,
                log_path    TEXT
            );

            -- ===== 多设备入站（投递队列）=====
            -- 设备登记：只用于展示与审计，不是任何事实来源。文件归属由 files.rel 首段推导。
            CREATE TABLE IF NOT EXISTS inbound_devices (
                job_id       INTEGER NOT NULL,
                name         TEXT NOT NULL,
                note         TEXT,
                created_at   INTEGER NOT NULL,
                last_seen_at INTEGER,
                -- 只有确认过的设备才允许凭 .qm-delete 删除云端文件。
                -- 自动登记只代表「见过」，不能自动获得删除权。
                trusted      INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (job_id, name),
                FOREIGN KEY (job_id) REFERENCES jobs(id) ON DELETE CASCADE
            );

            -- 单文件失败隔离。last_size/last_mtime_ns 是「内容变了就自动放行」的依据；
            -- last_run_id 用于同一轮内去重，否则一批里失败几次就凑满「几轮」。
            CREATE TABLE IF NOT EXISTS inbound_failures (
                job_id          INTEGER NOT NULL,
                rel             TEXT NOT NULL,
                attempts        INTEGER NOT NULL DEFAULT 0,
                quarantined     INTEGER NOT NULL DEFAULT 0,
                last_size       INTEGER NOT NULL DEFAULT -1,
                last_mtime_ns   INTEGER NOT NULL DEFAULT -1,
                last_run_id     INTEGER,
                first_failed_at INTEGER NOT NULL,
                last_failed_at  INTEGER NOT NULL,
                last_error      TEXT,
                PRIMARY KEY (job_id, rel),
                FOREIGN KEY (job_id) REFERENCES jobs(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_inbound_failures_q
                ON inbound_failures(job_id, quarantined);

            -- 删除账本：客户端删除请求 + 每条删除的审计，终态行保留不清。
            CREATE TABLE IF NOT EXISTS inbound_tombstones (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id      INTEGER NOT NULL,
                rel         TEXT NOT NULL,
                device      TEXT,
                marker_path TEXT NOT NULL,
                source      TEXT NOT NULL,
                status      TEXT NOT NULL,
                reason      TEXT,
                created_at  INTEGER NOT NULL,
                updated_at  INTEGER NOT NULL,
                FOREIGN KEY (job_id) REFERENCES jobs(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_inbound_tombstones_open
                ON inbound_tombstones(job_id, status, id);
            CREATE INDEX IF NOT EXISTS idx_inbound_tombstones_job
                ON inbound_tombstones(job_id, id DESC);
            "#,
        )
        .map_err(|e| format!("建表失败: {e}"))?;
        // 标记可能跨多轮保留。已拒绝的旧请求也要保护到原标记清理完成。
        let has_consumed: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('inbound_tombstones')
                 WHERE name = 'marker_consumed')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("检查删除账本失败: {e}"))?;
        if !has_consumed {
            conn.execute_batch(
                "ALTER TABLE inbound_tombstones ADD COLUMN marker_consumed INTEGER NOT NULL DEFAULT 0;
                 UPDATE inbound_tombstones SET marker_consumed = 1 WHERE status IN ('deleted','skipped');",
            )
            .map_err(|e| format!("升级删除账本失败: {e}"))?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_inbound_marker_active
             ON inbound_tombstones(job_id, marker_path, rel) WHERE marker_consumed = 0;",
        )
        .map_err(|e| format!("创建删除标记索引失败: {e}"))?;
        for (column, ty) in [
            ("secret", "TEXT"), ("last_success_at", "INTEGER"),
            ("source_bytes", "INTEGER"), ("source_files", "INTEGER"), ("source_at_ns", "INTEGER"),
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('inbound_devices') WHERE name=?1)",
                    [column],
                    |r| r.get(0),
                )
                .map_err(|e| format!("检查设备表失败: {e}"))?;
            if !exists {
                conn.execute_batch(&format!("ALTER TABLE inbound_devices ADD COLUMN {column} {ty}"))
                    .map_err(|e| format!("升级设备表失败: {e}"))?;
            }
        }
        if !conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name='device')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .map_err(|e| format!("读取会话结构失败: {e}"))?
        {
            conn.execute_batch(
                "ALTER TABLE sessions ADD COLUMN device TEXT NOT NULL DEFAULT '旧版会话'",
            )
            .map_err(|e| format!("升级会话表失败: {e}"))?;
        }
        if !conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('managed_devices') WHERE name='awaiting_first_poll')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .map_err(|e| format!("读取受管设备结构失败: {e}"))?
        {
            conn.execute_batch(
                "ALTER TABLE managed_devices ADD COLUMN awaiting_first_poll INTEGER NOT NULL DEFAULT 0;
                 UPDATE managed_devices SET awaiting_first_poll=1 WHERE secret IS NOT NULL AND seen IS NULL;",
            )
            .map_err(|e| format!("升级受管设备表失败: {e}"))?;
        }
        conn.pragma_update(None, "user_version", 9)
            .map_err(|e| format!("写入 schema 版本失败: {e}"))?;
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        // 连接被 panic 毒化时继续用：SQLite 本身没有跨语句的中间状态
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---------- 设置 ----------

    pub fn get_setting(&self, key: &str) -> Result<Option<String>, String> {
        let conn = self.lock();
        conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("读设置失败: {e}"))
    }

    pub fn delete_setting(&self, key: &str) -> Result<(), String> {
        let conn = self.lock();
        conn.execute("DELETE FROM settings WHERE key = ?1", params![key])
            .map_err(|e| format!("删设置失败: {e}"))?;
        Ok(())
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO settings(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map_err(|e| format!("写设置失败: {e}"))?;
        Ok(())
    }

    pub fn policy(&self) -> Policy {
        let raw = self.get_setting("policy").ok().flatten();
        Policy::from_json_or_default(raw.as_deref())
    }

    pub fn set_policy(&self, policy: &Policy) -> Result<(), String> {
        let json = serde_json::to_string(policy).map_err(|e| format!("策略序列化失败: {e}"))?;
        self.set_setting("policy", &json)
    }

    /// 全局入站源（投递目录 + 默认参数）。没配过或 JSON 损坏都按 `None` 处理：
    /// 它只是新建队列时的默认值，缺了不该让整个入站页报错。
    pub fn inbound_source(&self) -> Option<crate::model::InboundSource> {
        let raw = self
            .get_setting(crate::model::InboundSource::SETTING_KEY)
            .ok()
            .flatten()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn set_inbound_source(&self, source: &crate::model::InboundSource) -> Result<(), String> {
        let json = serde_json::to_string(source).map_err(|e| format!("入站源序列化失败: {e}"))?;
        self.set_setting(crate::model::InboundSource::SETTING_KEY, &json)
    }

    pub fn clear_inbound_source(&self) -> Result<(), String> {
        // 显式清除后保留标记，避免重启时再次自动启用。
        self.set_setting(crate::model::InboundSource::SETTING_KEY, "null")
    }

    // ---------- 目的地 ----------

    pub fn list_destinations(&self) -> Result<Vec<DestinationRow>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, name, kind, config, secret, created_at, updated_at
                 FROM destinations ORDER BY id",
            )
            .map_err(|e| format!("查询目的地失败: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(DestinationRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    kind: r.get(2)?,
                    config_json: r.get(3)?,
                    secret_sealed: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            })
            .map_err(|e| format!("查询目的地失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("读取目的地失败: {e}"))
    }

    pub fn get_destination(&self, id: i64) -> Result<Option<DestinationRow>, String> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, name, kind, config, secret, created_at, updated_at
             FROM destinations WHERE id = ?1",
            params![id],
            |r| {
                Ok(DestinationRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    kind: r.get(2)?,
                    config_json: r.get(3)?,
                    secret_sealed: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            },
        )
        .optional()
        .map_err(|e| format!("读取目的地失败: {e}"))
    }

    pub fn insert_destination(
        &self,
        name: &str,
        kind: &str,
        config_json: &str,
        secret_sealed: Option<&str>,
    ) -> Result<i64, String> {
        let now = now();
        let conn = self.lock();
        conn.execute(
            "INSERT INTO destinations(name, kind, config, secret, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?5)",
            params![name, kind, config_json, secret_sealed, now],
        )
        .map_err(|e| format!("新增目的地失败: {e}"))?;
        Ok(conn.last_insert_rowid())
    }

    /// 文件、归档等记录仅按 job_id 归属。变更云端位置后不能继续相信旧记录，
    /// 也不能为允许编辑而清掉旧索引或待清理项。检查与 UPDATE 共用同一连接锁。
    fn check_relocation(conn: &Connection, job_id: i64) -> Result<(), String> {
        let used: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE job_id=?1)
                  OR EXISTS(SELECT 1 FROM remote_dirs WHERE job_id=?1)
                  OR EXISTS(SELECT 1 FROM pending_uploads WHERE job_id=?1)
                  OR EXISTS(SELECT 1 FROM archives WHERE job_id=?1)
                  OR EXISTS(SELECT 1 FROM inbound_tombstones WHERE job_id=?1 AND marker_consumed=0)
                  OR EXISTS(SELECT 1 FROM runs WHERE job_id=?1 AND status='running')",
                [job_id],
                |r| r.get(0),
            )
            .map_err(|e| format!("检查任务的云端记录失败: {e}"))?;
        if used {
            return Err("任务正在运行或已有云端记录，不能直接更换备份位置。请保留原任务，另建指向新位置的任务，确认备份完成后再停用原任务。".into());
        }
        Ok(())
    }

    /// 入站编辑先提示不能移动，避免用户不必要地撤销脚本授权。保存时仍会复核。
    pub fn check_job_relocation(&self, id: i64) -> Result<(), String> {
        Self::check_relocation(&self.lock(), id)
    }

    pub fn update_destination(
        &self,
        id: i64,
        name: &str,
        config_json: &str,
        secret_sealed: Option<&str>,
    ) -> Result<(), String> {
        let now = now();
        let conn = self.lock();
        let previous: String = conn
            .query_row("SELECT config FROM destinations WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .map_err(|e| format!("读取原目的地失败: {e}"))?;
        if previous != config_json {
            let before: crate::model::DestConfig =
                serde_json::from_str(&previous).map_err(|_| "原目的地配置损坏，请新建目的地")?;
            let after: crate::model::DestConfig =
                serde_json::from_str(config_json).map_err(|_| "目的地配置无效")?;
            // 同一 CD2 下收窄根路径不会改变任务的绝对云端路径，允许清单迁移。
            if before.address.trim_end_matches('/') != after.address.trim_end_matches('/') {
                let mut stmt = conn
                    .prepare("SELECT id, name FROM jobs WHERE destination_id=?1")
                    .map_err(|e| format!("检查关联任务失败: {e}"))?;
                let rows = stmt
                    .query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| format!("查询关联任务失败: {e}"))?;
                for row in rows {
                    let (job, label) = row.map_err(|e| format!("读取关联任务失败: {e}"))?;
                    Self::check_relocation(&conn, job)
                        .map_err(|e| format!("不能修改 CD2 地址。关联任务「{label}」{e}"))?;
                }
            }
        }
        match secret_sealed {
            Some(s) => conn.execute(
                "UPDATE destinations SET name=?1, config=?2, secret=?3, updated_at=?4 WHERE id=?5",
                params![name, config_json, s, now, id],
            ),
            None => conn.execute(
                "UPDATE destinations SET name=?1, config=?2, updated_at=?3 WHERE id=?4",
                params![name, config_json, now, id],
            ),
        }
        .map_err(|e| format!("更新目的地失败: {e}"))?;
        Ok(())
    }

    pub fn delete_destination(&self, id: i64) -> Result<(), String> {
        let conn = self.lock();
        // 有任务在用就不许删
        let used: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM jobs WHERE destination_id = ?1",
                params![id],
                |r| r.get(0),
            )
            .map_err(|e| format!("检查目的地引用失败: {e}"))?;
        if used > 0 {
            return Err(format!("还有 {used} 个任务在用这个目的地，先删任务"));
        }
        conn.execute("DELETE FROM destinations WHERE id = ?1", params![id])
            .map_err(|e| format!("删除目的地失败: {e}"))?;
        Ok(())
    }

    // ---------- 任务 ----------

    fn job_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobRow> {
        Ok(JobRow {
            id: r.get(0)?,
            name: r.get(1)?,
            enabled: r.get::<_, i64>(2)? != 0,
            kind: r.get(3)?,
            destination_id: r.get(4)?,
            remote_dir: r.get(5)?,
            cron: r.get(6)?,
            keep: r.get(7)?,
            options_json: r.get(8)?,
            secret_sealed: r.get(9)?,
            created_at: r.get(10)?,
            updated_at: r.get(11)?,
        })
    }

    pub fn list_jobs(&self) -> Result<Vec<JobRow>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, name, enabled, kind, destination_id, remote_dir, cron, keep,
                        options, secret, created_at, updated_at
                 FROM jobs ORDER BY id",
            )
            .map_err(|e| format!("查询任务失败: {e}"))?;
        let rows = stmt
            .query_map([], Store::job_from_row)
            .map_err(|e| format!("查询任务失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("读取任务失败: {e}"))
    }

    pub fn job_by_name(&self, name: &str) -> Result<Option<JobRow>, String> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, name, enabled, kind, destination_id, remote_dir, cron, keep,
                    options, secret, created_at, updated_at
             FROM jobs WHERE name = ?1",
            params![name],
            Store::job_from_row,
        )
        .optional()
        .map_err(|e| format!("读取任务失败: {e}"))
    }

    pub fn get_job(&self, id: i64) -> Result<Option<JobRow>, String> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, name, enabled, kind, destination_id, remote_dir, cron, keep,
                    options, secret, created_at, updated_at
             FROM jobs WHERE id = ?1",
            params![id],
            Store::job_from_row,
        )
        .optional()
        .map_err(|e| format!("读取任务失败: {e}"))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_job(
        &self,
        name: &str,
        enabled: bool,
        kind: &str,
        destination_id: i64,
        remote_dir: &str,
        cron: Option<&str>,
        keep: Option<i64>,
        options_json: &str,
        secret_sealed: Option<&str>,
    ) -> Result<i64, String> {
        let now = now();
        let conn = self.lock();
        conn.execute(
            "INSERT INTO jobs(name, enabled, kind, destination_id, remote_dir, cron, keep,
                              options, secret, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
            params![
                name,
                enabled as i64,
                kind,
                destination_id,
                remote_dir,
                cron,
                keep,
                options_json,
                secret_sealed,
                now
            ],
        )
        .map_err(|e| format!("新增任务失败: {e}"))?;
        Ok(conn.last_insert_rowid())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_job(
        &self,
        id: i64,
        name: &str,
        enabled: bool,
        destination_id: i64,
        remote_dir: &str,
        cron: Option<&str>,
        keep: Option<i64>,
        options_json: &str,
        secret_sealed: Option<&str>,
    ) -> Result<(), String> {
        let now = now();
        let conn = self.lock();
        let moved: bool = conn
            .query_row(
                "SELECT destination_id<>?2 OR remote_dir<>?3 FROM jobs WHERE id=?1",
                params![id, destination_id, remote_dir],
                |r| r.get(0),
            )
            .map_err(|e| format!("读取原任务位置失败: {e}"))?;
        if moved {
            Self::check_relocation(&conn, id)?;
        }
        match secret_sealed {
            Some(s) => conn.execute(
                "UPDATE jobs SET name=?1, enabled=?2, destination_id=?3, remote_dir=?4, cron=?5,
                                 keep=?6, options=?7, secret=?8, updated_at=?9
                 WHERE id=?10",
                params![
                    name,
                    enabled as i64,
                    destination_id,
                    remote_dir,
                    cron,
                    keep,
                    options_json,
                    s,
                    now,
                    id
                ],
            ),
            None => conn.execute(
                "UPDATE jobs SET name=?1, enabled=?2, destination_id=?3, remote_dir=?4, cron=?5,
                                 keep=?6, options=?7, updated_at=?8
                 WHERE id=?9",
                params![
                    name,
                    enabled as i64,
                    destination_id,
                    remote_dir,
                    cron,
                    keep,
                    options_json,
                    now,
                    id
                ],
            ),
        }
        .map_err(|e| format!("更新任务失败: {e}"))?;
        Ok(())
    }

    /// 只切换任务的启用状态（「核对后一键启用」用；不改其它字段、不触发运行）。
    pub fn set_job_enabled(&self, id: i64, enabled: bool) -> Result<(), String> {
        let conn = self.lock();
        let changed = conn
            .execute(
                "UPDATE jobs SET enabled=?1, updated_at=?2 WHERE id=?3",
                params![enabled as i64, now(), id],
            )
            .map_err(|e| format!("更新任务启用状态失败: {e}"))?;
        if changed == 0 {
            return Err(format!("任务不存在: {id}"));
        }
        Ok(())
    }

    pub fn delete_job(&self, id: i64) -> Result<(), String> {
        let conn = self.lock();
        self.invalidate_usage(id);
        conn.execute("DELETE FROM files WHERE job_id = ?1", params![id])
            .map_err(|e| format!("删除任务失败: {e}"))?;
        conn.execute("DELETE FROM pending_uploads WHERE job_id = ?1", params![id])
            .map_err(|e| format!("删除任务失败: {e}"))?;
        conn.execute("DELETE FROM archives WHERE job_id = ?1", params![id])
            .map_err(|e| format!("删除任务失败: {e}"))?;
        conn.execute("DELETE FROM remote_dirs WHERE job_id = ?1", params![id])
            .map_err(|e| format!("删除任务失败: {e}"))?;
        conn.execute("DELETE FROM runs WHERE job_id = ?1", params![id])
            .map_err(|e| format!("删除任务失败: {e}"))?;
        // 入站三表显式删：降级回旧二进制时不会有代码清它们，只能靠 FK cascade 兜底。
        for table in ["inbound_devices", "inbound_failures", "inbound_tombstones"] {
            conn.execute(&format!("DELETE FROM {table} WHERE job_id = ?1"), params![id])
                .map_err(|e| format!("删除任务失败: {e}"))?;
        }
        conn.execute("DELETE FROM jobs WHERE id = ?1", params![id])
            .map_err(|e| format!("删除任务失败: {e}"))?;
        Ok(())
    }

    // ---------- 多设备入站：设备 ----------

    fn invalidate_usage(&self, job_id: i64) {
        self.device_usage.lock().unwrap().remove(&job_id);
        self.mirror_usage.lock().unwrap().remove(&job_id);
    }

    /// 普通镜像包括根目录文件，按整个任务缓存，索引变更时一起失效。
    pub fn mirror_usage(&self, job_id: i64) -> Result<(i64, i64), String> {
        let conn = self.lock();
        let mut cache = self.mirror_usage.lock().unwrap();
        if let Some(usage) = cache.get(&job_id) {
            return Ok(*usage);
        }
        let usage = conn.query_row(
            "SELECT count(*), coalesce(sum(max(size, 0)), 0) FROM files WHERE job_id=?1",
            [job_id], |r| Ok((r.get(0)?, r.get(1)?)),
        ).map_err(|e| format!("查询镜像容量失败: {e}"))?;
        cache.insert(job_id, usage);
        Ok(usage)
    }

    pub fn inbound_usage(&self, job_id: i64) -> Result<DeviceUsage, String> {
        let conn = self.lock();
        let mut cache = self.device_usage.lock().unwrap();
        if let Some(usage) = cache.get(&job_id) {
            return Ok(usage.clone());
        }
        // 与 device_of 一致，首段必须是设备目录，根文件不归属任何设备。
        let mut stmt = conn.prepare(
            "SELECT substr(rel, 1, instr(rel, '/') - 1), count(*), sum(max(size, 0))
             FROM files WHERE job_id = ?1 AND instr(rel, '/') > 1 GROUP BY 1",
        ).map_err(|e| format!("查询设备容量失败: {e}"))?;
        let usage = stmt.query_map([job_id], |r| {
            Ok((r.get(0)?, (r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64)))
        })
            .and_then(|rows| rows.collect::<Result<DeviceUsage, _>>())
            .map_err(|e| format!("读取设备容量失败: {e}"))?;
        cache.insert(job_id, usage.clone());
        Ok(usage)
    }

    /// 网页和开放 API 都能预登记设备。只有实际投递、扫描或索引记录才表明计划用过。
    pub fn awaiting_first_push(&self, id: i64) -> Result<bool, String> {
        self.lock().query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM inbound_devices WHERE job_id=?1
                       AND (last_seen_at IS NOT NULL OR last_success_at IS NOT NULL OR source_at_ns IS NOT NULL))
                AND NOT EXISTS (SELECT 1 FROM files WHERE job_id=?1)
                AND NOT EXISTS (SELECT 1 FROM inbound_failures WHERE job_id=?1)
                AND NOT EXISTS (SELECT 1 FROM inbound_tombstones WHERE job_id=?1)
                AND NOT EXISTS (SELECT 1 FROM pending_uploads WHERE job_id=?1)",
            [id],
            |row| row.get(0),
        ).map_err(|e| format!("检查首次推送状态失败: {e}"))
    }

    pub fn list_inbound_devices(&self, job_id: i64) -> Result<Vec<InboundDeviceRow>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT job_id, name, note, created_at, last_seen_at, trusted, last_success_at, secret IS NOT NULL,
                        source_bytes, source_files, source_at_ns
                 FROM inbound_devices WHERE job_id = ?1 ORDER BY name",
            )
            .map_err(|e| format!("查询入站设备失败: {e}"))?;
        let rows = stmt
            .query_map(params![job_id], |r| {
                Ok(InboundDeviceRow {
                    job_id: r.get(0)?,
                    name: r.get(1)?,
                    note: r.get(2)?,
                    created_at: r.get(3)?,
                    last_seen_at: r.get(4)?,
                    trusted: r.get::<_, i64>(5)? != 0,
                    last_success_at: r.get(6)?,
                    receipts_enabled: r.get(7)?,
                    source_bytes: r.get(8)?,
                    source_files: r.get(9)?,
                    source_at_ns: r.get(10)?,
                })
            })
            .map_err(|e| format!("查询入站设备失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("查询入站设备失败: {e}"))
    }

    /// 仅更新展示数据，旧标记重试不能回退容量或改变设备信任状态。
    pub fn save_device_capacity(
        &self, job: i64, name: &str, bytes: i64, files: i64, at_ns: i64,
    ) -> Result<(), String> {
        let ts = now();
        let at_ns = at_ns.clamp(0, (ts + 1) * 1_000_000_000 - 1);
        self.lock().execute(
            "INSERT INTO inbound_devices(job_id,name,created_at,last_seen_at,source_bytes,source_files,source_at_ns)
             VALUES(?1,?2,?3,?3,?4,?5,?6)
             ON CONFLICT(job_id,name) DO UPDATE SET last_seen_at=?3,source_bytes=?4,source_files=?5,source_at_ns=?6
             WHERE source_at_ns IS NULL OR source_at_ns <= ?6",
            params![job, name, ts, bytes, files, at_ns],
        ).map_err(|e| format!("保存设备容量失败: {e}"))?;
        Ok(())
    }

    /// 登记设备；已登记则原样保留（不覆盖 note）。
    pub fn register_inbound_device(
        &self,
        job_id: i64,
        name: &str,
        note: Option<&str>,
    ) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO inbound_devices(job_id, name, note, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(job_id, name) DO NOTHING",
            params![job_id, name, note, now()],
        )
        .map_err(|e| format!("登记入站设备失败: {e}"))?;
        Ok(())
    }

    /// 记录最近一次在源目录里见到这个设备；未登记的设备不建行（避免扫描把垃圾目录登记进来）。
    pub fn touch_inbound_device(&self, job_id: i64, name: &str, seen_at: i64) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "UPDATE inbound_devices SET last_seen_at = ?3 WHERE job_id = ?1 AND name = ?2",
            params![job_id, name, seen_at],
        )
        .map_err(|e| format!("更新入站设备失败: {e}"))?;
        Ok(())
    }

    /// 确认/取消确认一台设备。只有确认过的设备才能凭 `.qm-delete` 删除云端文件——
    /// 自动登记只是「见过」，不代表可信。
    pub fn set_inbound_device_trusted(
        &self,
        job_id: i64,
        name: &str,
        trusted: bool,
    ) -> Result<(), String> {
        let conn = self.lock();
        let ts = now();
        conn.execute(
            "INSERT INTO inbound_devices(job_id, name, created_at, trusted)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(job_id, name) DO UPDATE SET trusted = excluded.trusted",
            params![job_id, name, ts, trusted as i64],
        )
        .map_err(|e| format!("更新设备信任状态失败: {e}"))?;
        Ok(())
    }

    pub fn set_receipt_secret(&self, job: i64, device: &str, sealed: Option<&str>) -> Result<(), String> {
        self.lock().execute(
            "INSERT INTO inbound_devices(job_id, name, created_at, secret) VALUES(?1,?2,?3,?4)
             ON CONFLICT(job_id,name) DO UPDATE SET secret=excluded.secret",
            params![job, device, now(), sealed],
        ).map_err(|e| format!("保存回执权限失败: {e}"))?;
        Ok(())
    }

    pub fn receipt_secret(&self, job: i64, device: &str) -> Result<Option<String>, String> {
        self.lock().query_row(
            "SELECT secret FROM inbound_devices WHERE job_id=?1 AND name=?2 AND secret IS NOT NULL",
            params![job, device], |r| r.get(0),
        ).optional().map_err(|e| format!("读取回执权限失败: {e}"))
    }

    /// 按主键逐项查询，禁止列举其它文件或设备。版本与上传时的索引比较规则一致。
    pub fn receipt_states(
        &self,
        job: i64,
        device: &str,
        remote_dir: &str,
        files: &[crate::model::ReceiptFile],
    ) -> Result<Vec<String>, String> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT CASE
             WHEN EXISTS(SELECT 1 FROM files WHERE job_id=?1 AND rel=?2 AND size=?3
                         AND mtime_ns=?4 AND remote_path=?5) THEN 'confirmed'
             ELSE COALESCE((SELECT CASE WHEN quarantined THEN 'quarantined' ELSE 'retrying' END
                            FROM inbound_failures WHERE job_id=?1 AND rel=?2
                            AND last_size=?3 AND last_mtime_ns=?4), 'pending') END"
        ).map_err(|e| format!("准备回执查询失败: {e}"))?;
        files.iter().map(|file| {
            let rel = format!("{device}/{}", file.rel);
            let remote = crate::destination::join_path(remote_dir, &rel);
            stmt.query_row(params![job, rel, file.size, file.mtime_ns, remote], |r| r.get(0))
                .map_err(|e| format!("读取文件回执失败: {e}"))
        }).collect()
    }

    pub fn note_device_success(&self, job: i64, device: &str) -> Result<(), String> {
        self.lock().execute(
            "UPDATE inbound_devices SET last_success_at=?3
             WHERE job_id=?1 AND name=?2 AND last_success_at IS NOT ?3",
            params![job, device, now()],
        ).map_err(|e| format!("更新设备上传时间失败: {e}"))?;
        Ok(())
    }

    // ---------- 多设备入站：失败与隔离 ----------

    pub fn load_inbound_failures(&self, job_id: i64) -> Result<Vec<InboundFailureRow>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT job_id, rel, attempts, quarantined, last_size, last_mtime_ns,
                        last_run_id, first_failed_at, last_failed_at, last_error
                 FROM inbound_failures WHERE job_id = ?1 ORDER BY rel",
            )
            .map_err(|e| format!("查询失败记录失败: {e}"))?;
        let rows = stmt
            .query_map(params![job_id], |r| {
                Ok(InboundFailureRow {
                    job_id: r.get(0)?,
                    rel: r.get(1)?,
                    attempts: r.get::<_, i64>(2)? as u32,
                    quarantined: r.get::<_, i64>(3)? != 0,
                    last_size: r.get(4)?,
                    last_mtime_ns: r.get(5)?,
                    last_run_id: r.get(6)?,
                    first_failed_at: r.get(7)?,
                    last_failed_at: r.get(8)?,
                    last_error: r.get(9)?,
                })
            })
            .map_err(|e| format!("查询失败记录失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("查询失败记录失败: {e}"))
    }

    /// 列出失败记录；`only_quarantined` 只返回已隔离的。
    pub fn list_inbound_failures(
        &self,
        job_id: i64,
        only_quarantined: bool,
    ) -> Result<Vec<InboundFailureRow>, String> {
        let all = self.load_inbound_failures(job_id)?;
        Ok(if only_quarantined {
            all.into_iter().filter(|r| r.quarantined).collect()
        } else {
            all
        })
    }

    /// 记一次失败，返回是否已进入隔离。
    ///
    /// 同一轮内对同一个 `rel` 只计一次（`last_run_id` 去重）；内容的 size/mtime 变了
    /// 就重新计数，这样客户端修好或重推的文件能自动恢复。
    pub fn record_inbound_failure(
        &self,
        job_id: i64,
        rel: &str,
        run_id: i64,
        size: i64,
        mtime_ns: i64,
        err: &str,
        isolate_after: u32,
    ) -> Result<bool, String> {
        let conn = self.lock();
        let existing: Option<(i64, i64, i64, Option<i64>)> = conn
            .query_row(
                "SELECT attempts, last_size, last_mtime_ns, last_run_id
                 FROM inbound_failures WHERE job_id = ?1 AND rel = ?2",
                params![job_id, rel],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| format!("记录失败状态失败: {e}"))?;

        let ts = now();
        let (attempts, first) = match existing {
            None => (1, ts),
            Some((attempts, last_size, last_mtime, last_run)) => {
                let same_content = last_size == size && last_mtime == mtime_ns;
                if last_run == Some(run_id) {
                    // 同一轮里的重复失败（一批里重试多次）不重复计数
                    (attempts.max(1), ts)
                } else if same_content {
                    (attempts + 1, ts)
                } else {
                    (1, ts)
                }
            }
        };
        let threshold = isolate_after.max(1) as i64;
        let quarantine = attempts >= threshold;

        // first_failed_at 保留第一次的时间：用 UPSERT 时只在内容变化/新行时刷新。
        let first_failed_at: i64 = conn
            .query_row(
                "SELECT first_failed_at FROM inbound_failures WHERE job_id = ?1 AND rel = ?2",
                params![job_id, rel],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("记录失败状态失败: {e}"))?
            .unwrap_or(first);

        conn.execute(
            "INSERT INTO inbound_failures(
                 job_id, rel, attempts, quarantined, last_size, last_mtime_ns,
                 last_run_id, first_failed_at, last_failed_at, last_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(job_id, rel) DO UPDATE SET
                 attempts = excluded.attempts,
                 quarantined = excluded.quarantined,
                 last_size = excluded.last_size,
                 last_mtime_ns = excluded.last_mtime_ns,
                 last_run_id = excluded.last_run_id,
                 first_failed_at = excluded.first_failed_at,
                 last_failed_at = excluded.last_failed_at,
                 last_error = excluded.last_error",
            params![
                job_id,
                rel,
                attempts,
                quarantine as i64,
                size,
                mtime_ns,
                run_id,
                first_failed_at,
                ts,
                err
            ],
        )
        .map_err(|e| format!("记录失败状态失败: {e}"))?;
        Ok(quarantine)
    }

    pub fn clear_inbound_failure(&self, job_id: i64, rel: &str) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM inbound_failures WHERE job_id = ?1 AND rel = ?2",
            params![job_id, rel],
        )
        .map_err(|e| format!("清除失败记录失败: {e}"))?;
        Ok(())
    }

    /// 清空某个任务的全部失败/隔离记录（`reset-index`、人工放行）。
    pub fn clear_inbound_failures(&self, job_id: i64) -> Result<usize, String> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM inbound_failures WHERE job_id = ?1",
            params![job_id],
        )
        .map_err(|e| format!("清空失败记录失败: {e}"))
    }

    // ---------- 多设备入站：删除账本 ----------

    /// 写入一条删除请求；同一标记未清理前，已拒绝、跳过或执行的路径也不能重复入账。
    pub fn ingest_tombstone(
        &self,
        job_id: i64,
        marker_path: &str,
        rel: &str,
        device: Option<&str>,
        source: &str,
        status: &str,
        reason: Option<&str>,
    ) -> Result<i64, String> {
        let conn = self.lock();
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM inbound_tombstones
                 WHERE job_id = ?1 AND marker_path = ?2 AND rel = ?3
                   AND marker_consumed = 0
                 ORDER BY id LIMIT 1",
                params![job_id, marker_path, rel],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("写入删除账本失败: {e}"))?;
        if let Some(id) = existing {
            return Ok(id);
        }
        let ts = now();
        conn.execute(
            "INSERT INTO inbound_tombstones(
                 job_id, rel, device, marker_path, source, status, reason, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            params![job_id, rel, device, marker_path, source, status, reason, ts],
        )
        .map_err(|e| format!("写入删除账本失败: {e}"))?;
        Ok(conn.last_insert_rowid())
    }

    /// 预览按未消费的标记匹配旧决定，避免把已拒绝或已执行的请求当作新请求。
    pub fn marker_decisions(
        &self,
        job_id: i64,
    ) -> Result<BTreeMap<(String, String), String>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT marker_path, rel, status FROM inbound_tombstones
             WHERE job_id=?1 AND marker_consumed=0",
            )
            .map_err(|e| format!("查询删除决定失败: {e}"))?;
        stmt.query_map([job_id], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))
            .and_then(|rows| rows.collect())
            .map_err(|e| format!("读取删除决定失败: {e}"))
    }

    pub fn list_open_tombstones(&self, job_id: i64) -> Result<Vec<InboundTombstoneRow>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, job_id, rel, device, marker_path, source, status, reason,
                        created_at, updated_at
                 FROM inbound_tombstones
                 WHERE job_id = ?1 AND status IN ('pending', 'pending_confirm', 'failed')
                 ORDER BY id",
            )
            .map_err(|e| format!("查询删除账本失败: {e}"))?;
        let rows = stmt
            .query_map(params![job_id], row_to_tombstone)
            .map_err(|e| format!("查询删除账本失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("查询删除账本失败: {e}"))
    }

    pub fn list_tombstones(
        &self,
        job_id: i64,
        status: Option<&str>,
        limit: i64,
    ) -> Result<Vec<InboundTombstoneRow>, String> {
        let conn = self.lock();
        let limit = limit.clamp(1, 2000);
        let mut stmt = conn
            .prepare(
                "SELECT id, job_id, rel, device, marker_path, source, status, reason,
                        created_at, updated_at
                 FROM inbound_tombstones
                 WHERE job_id = ?1 AND (?2 IS NULL OR status = ?2)
                 ORDER BY id DESC LIMIT ?3",
            )
            .map_err(|e| format!("查询删除账本失败: {e}"))?;
        let rows = stmt
            .query_map(params![job_id, status, limit], row_to_tombstone)
            .map_err(|e| format!("查询删除账本失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("查询删除账本失败: {e}"))
    }

    /// 只允许审批仍待确认的请求，避免过期页面覆盖已作出的决定。设备信任独立管理。
    pub fn review_tombstone(&self, job_id: i64, id: i64, approve: bool) -> Result<bool, String> {
        use crate::model::tombstone_status as ts;
        let (status, reason) = if approve {
            (ts::PENDING, "已人工确认，下一轮执行")
        } else {
            (ts::REJECTED, "已人工拒绝")
        };
        self.lock()
            .execute(
                "UPDATE inbound_tombstones SET status = ?3, reason = ?4, updated_at = ?5
                 WHERE job_id = ?1 AND id = ?2 AND status = 'pending_confirm'",
                params![job_id, id, status, reason, now()],
            )
            .map(|n| n == 1)
            .map_err(|e| format!("审批删除请求失败: {e}"))
    }

    /// 只有共享标记清理成功后，才允许同一路径的新删除请求入账。
    pub fn consume_marker(&self, job_id: i64, marker: &str) -> Result<(), String> {
        self.lock()
            .execute(
                "UPDATE inbound_tombstones SET marker_consumed = 1
                 WHERE job_id = ?1 AND marker_path = ?2 AND marker_consumed = 0",
                params![job_id, marker],
            )
            .map_err(|e| format!("更新删除标记状态失败: {e}"))?;
        Ok(())
    }

    pub fn mark_tombstone(
        &self,
        id: i64,
        status: &str,
        reason: Option<&str>,
    ) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "UPDATE inbound_tombstones SET status = ?2, reason = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, status, reason, now()],
        )
        .map_err(|e| format!("更新删除账本失败: {e}"))?;
        Ok(())
    }

    /// 某个标记文件是否还有未终态请求（决定处理完后能不能删掉标记文件）。
    pub fn open_tombstone_count_of_marker(
        &self,
        job_id: i64,
        marker_path: &str,
    ) -> Result<usize, String> {
        let conn = self.lock();
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM inbound_tombstones
                 WHERE job_id = ?1 AND marker_path = ?2
                   AND status IN ('pending', 'pending_confirm', 'failed')",
                params![job_id, marker_path],
                |r| r.get(0),
            )
            .map_err(|e| format!("查询删除账本失败: {e}"))?;
        Ok(n as usize)
    }

    // ---------- 运行记录 ----------

    pub fn start_run(&self, job_id: i64, trigger: &str, log_path: &str) -> Result<i64, String> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO runs(job_id, trigger, status, started_at, log_path)
             VALUES(?1, ?2, 'running', ?3, ?4)",
            params![job_id, trigger, now(), log_path],
        )
        .map_err(|e| format!("创建运行记录失败: {e}"))?;
        Ok(conn.last_insert_rowid())
    }

    pub fn finish_run(
        &self,
        id: i64,
        status: &str,
        stats: &RunStats,
        error: Option<&str>,
    ) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET status=?1, finished_at=?2, stats=?3, error=?4 WHERE id=?5",
            params![status, now(), stats.to_json(), error, id],
        )
        .map_err(|e| format!("更新运行记录失败: {e}"))?;
        Ok(())
    }

    /// 程序重启时把遗留的 running 记录标成失败。
    pub fn fail_stale_runs(&self) -> Result<usize, String> {
        let conn = self.lock();
        let n = conn
            .execute(
                "UPDATE runs SET status='failed', finished_at=?1,
                        error='程序重启时任务被中断'
                 WHERE status='running'",
                params![now()],
            )
            .map_err(|e| format!("清理中断记录失败: {e}"))?;
        Ok(n)
    }

    pub fn run_by_id(&self, id: i64) -> Result<Option<RunRow>, String> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, job_id, trigger, status, started_at, finished_at, stats, error, log_path
             FROM runs WHERE id = ?1",
            params![id],
            |r| {
                Ok(RunRow {
                    id: r.get(0)?,
                    job_id: r.get(1)?,
                    trigger: r.get(2)?,
                    status: r.get(3)?,
                    started_at: r.get(4)?,
                    finished_at: r.get(5)?,
                    stats_json: r.get(6)?,
                    error: r.get(7)?,
                    log_path: r.get(8)?,
                })
            },
        )
        .optional()
        .map_err(|e| format!("读取运行记录失败: {e}"))
    }

    pub fn list_runs(&self, job_id: Option<i64>, limit: i64) -> Result<Vec<RunRow>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, job_id, trigger, status, started_at, finished_at, stats, error, log_path
                 FROM runs
                 WHERE (?1 IS NULL OR job_id = ?1)
                 ORDER BY id DESC LIMIT ?2",
            )
            .map_err(|e| format!("查询运行记录失败: {e}"))?;
        let rows = stmt
            .query_map(params![job_id, limit], |r| {
                Ok(RunRow {
                    id: r.get(0)?,
                    job_id: r.get(1)?,
                    trigger: r.get(2)?,
                    status: r.get(3)?,
                    started_at: r.get(4)?,
                    finished_at: r.get(5)?,
                    stats_json: r.get(6)?,
                    error: r.get(7)?,
                    log_path: r.get(8)?,
                })
            })
            .map_err(|e| format!("查询运行记录失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("读取运行记录失败: {e}"))
    }

    pub fn last_success_stats(&self, job_id: i64) -> Result<Option<(i64, RunStats)>, String> {
        let latest = self.lock().query_row(
            "SELECT started_at, stats FROM runs WHERE job_id=?1 AND status='success'
             AND stats IS NOT NULL ORDER BY id DESC LIMIT 1",
            [job_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        ).optional().map_err(|e| format!("查询成功运行结果失败: {e}"))?
            .and_then(|(at, raw)| Some((at, serde_json::from_str::<RunStats>(&raw).ok()?)));
        Ok(latest)
    }

    /// 最新一次成功的归档或逻辑导出与历史版本分开计算。
    pub fn archive_usage(&self, job_id: i64) -> Result<ArchiveUsage, String> {
        let latest = self.last_success_stats(job_id)?;
        let (files, bytes) = self.lock().query_row(
            "SELECT count(*), coalesce(sum(size),0) FROM archives WHERE job_id=?1",
            [job_id], |r| Ok((r.get(0)?, r.get(1)?)),
        ).map_err(|e| format!("查询归档容量失败: {e}"))?;
        Ok(ArchiveUsage { latest, files, bytes })
    }

    /// 最近一次采到非空 MySQL 容量的运行开始时间与容量表。
    /// 首页用它展示最近一次已知容量，避免运行中（stats 未落库）或单轮采集失败时数据消失。
    pub fn last_mysql_sizes(
        &self,
        job_id: i64,
    ) -> Result<Option<(i64, std::collections::BTreeMap<String, u64>)>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT started_at, stats FROM runs
                 WHERE job_id = ?1 AND stats LIKE '%mysql\\_sizes%' ESCAPE '\\'
                 ORDER BY id DESC",
            )
            .map_err(|e| format!("查询运行统计失败: {e}"))?;
        let rows = stmt
            .query_map(params![job_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| format!("查询运行统计失败: {e}"))?;
        for row in rows {
            let (started_at, stats) = row.map_err(|e| format!("读取运行统计失败: {e}"))?;
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&stats) else {
                continue;
            };
            let Some(raw) = val.get("mysql_sizes").cloned() else {
                continue;
            };
            let Ok(map) =
                serde_json::from_value::<std::collections::BTreeMap<String, u64>>(raw)
            else {
                continue;
            };
            if !map.is_empty() {
                return Ok(Some((started_at, map)));
            }
        }
        Ok(None)
    }

    // ---------- 文件索引 ----------

    pub fn load_files(&self, job_id: i64) -> Result<Vec<FileRow>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT job_id, rel, size, mtime_ns, sha1, remote_path, updated_at
                 FROM files WHERE job_id = ?1",
            )
            .map_err(|e| format!("查询索引失败: {e}"))?;
        let rows = stmt
            .query_map(params![job_id], |r| {
                Ok(FileRow {
                    job_id: r.get(0)?,
                    rel: r.get(1)?,
                    size: r.get(2)?,
                    mtime_ns: r.get(3)?,
                    sha1: r.get(4)?,
                    remote_path: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            })
            .map_err(|e| format!("查询索引失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("读取索引失败: {e}"))
    }

    pub fn upsert_file(&self, row: &FileRow) -> Result<(), String> {
        let conn = self.lock();
        self.invalidate_usage(row.job_id);
        conn.execute(
            "INSERT INTO files(job_id, rel, size, mtime_ns, sha1, remote_path, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(job_id, rel) DO UPDATE SET
                 size = excluded.size, mtime_ns = excluded.mtime_ns, sha1 = excluded.sha1,
                 remote_path = excluded.remote_path, updated_at = excluded.updated_at",
            params![
                row.job_id,
                row.rel,
                row.size,
                row.mtime_ns,
                row.sha1,
                row.remote_path,
                row.updated_at
            ],
        )
        .map_err(|e| format!("写索引失败: {e}"))?;
        Ok(())
    }

    pub fn delete_file_row(&self, job_id: i64, rel: &str) -> Result<(), String> {
        let conn = self.lock();
        self.invalidate_usage(job_id);
        conn.execute(
            "DELETE FROM files WHERE job_id = ?1 AND rel = ?2",
            params![job_id, rel],
        )
        .map_err(|e| format!("删索引失败: {e}"))?;
        Ok(())
    }

    pub fn clear_files(&self, job_id: i64) -> Result<(), String> {
        let conn = self.lock();
        self.invalidate_usage(job_id);
        conn.execute("DELETE FROM files WHERE job_id = ?1", params![job_id])
            .map_err(|e| format!("清空索引失败: {e}"))?;
        Ok(())
    }

    // ---------- 待清理的临时上传 ----------

    pub fn add_pending(&self, job_id: i64, remote_temp_path: &str) -> Result<i64, String> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO pending_uploads(job_id, remote_temp_path, created_at) VALUES(?1, ?2, ?3)",
            params![job_id, remote_temp_path, now()],
        )
        .map_err(|e| format!("记录待清理临时文件失败: {e}"))?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_pending(&self, job_id: i64) -> Result<Vec<PendingRow>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, job_id, remote_temp_path, created_at
                 FROM pending_uploads WHERE job_id = ?1 ORDER BY id",
            )
            .map_err(|e| format!("查询临时文件失败: {e}"))?;
        let rows = stmt
            .query_map(params![job_id], |r| {
                Ok(PendingRow {
                    id: r.get(0)?,
                    job_id: r.get(1)?,
                    remote_temp_path: r.get(2)?,
                    created_at: r.get(3)?,
                })
            })
            .map_err(|e| format!("查询临时文件失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("读取临时文件失败: {e}"))
    }

    pub fn remove_pending(&self, id: i64) -> Result<(), String> {
        let conn = self.lock();
        conn.execute("DELETE FROM pending_uploads WHERE id = ?1", params![id])
            .map_err(|e| format!("清理临时文件记录失败: {e}"))?;
        Ok(())
    }

    // ---------- 归档 ----------

    pub fn add_archive(
        &self,
        job_id: i64,
        remote_path: &str,
        size: i64,
        sha1: Option<&str>,
    ) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO archives(job_id, remote_path, size, sha1, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(remote_path) DO UPDATE SET size = excluded.size, sha1 = excluded.sha1",
            params![job_id, remote_path, size, sha1, now()],
        )
        .map_err(|e| format!("记录归档失败: {e}"))?;
        Ok(())
    }

    pub fn list_archives(&self, job_id: i64) -> Result<Vec<ArchiveRow>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, job_id, remote_path, size, sha1, created_at
                 FROM archives WHERE job_id = ?1 ORDER BY id DESC",
            )
            .map_err(|e| format!("查询归档失败: {e}"))?;
        let rows = stmt
            .query_map(params![job_id], |r| {
                Ok(ArchiveRow {
                    id: r.get(0)?,
                    job_id: r.get(1)?,
                    remote_path: r.get(2)?,
                    size: r.get(3)?,
                    sha1: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })
            .map_err(|e| format!("查询归档失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("读取归档失败: {e}"))
    }

    pub fn remove_archive(&self, remote_path: &str) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM archives WHERE remote_path = ?1",
            params![remote_path],
        )
        .map_err(|e| format!("删除归档记录失败: {e}"))?;
        Ok(())
    }

    // ---------- 网页会话 ----------

    pub fn get_session(&self, token: &str) -> Result<Option<(String, i64)>, String> {
        let conn = self.lock();
        conn.query_row(
            "SELECT csrf, last_seen FROM sessions WHERE token = ?1",
            params![token],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(|e| format!("读取会话失败: {e}"))
    }

    pub fn touch_session(&self, token: &str, ts: i64) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "UPDATE sessions SET last_seen = ?1 WHERE token = ?2",
            params![ts, token],
        )
        .map_err(|e| format!("更新会话失败: {e}"))?;
        Ok(())
    }

    pub fn drop_session(&self, token: &str) -> Result<(), String> {
        let conn = self.lock();
        conn.execute("DELETE FROM sessions WHERE token = ?1", params![token])
            .map_err(|e| format!("删除会话失败: {e}"))?;
        Ok(())
    }

    /// 清掉超过保留期的会话（启动时调用）。
    pub fn prune_sessions(&self, cutoff: i64) -> Result<usize, String> {
        let conn = self.lock();
        conn.execute("DELETE FROM sessions WHERE last_seen < ?1", params![cutoff])
            .map_err(|e| format!("清理会话失败: {e}"))
    }

    // ---------- 已确认存在的远端目录 ----------

    pub fn load_dirs(&self, job_id: i64) -> Result<Vec<String>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT path FROM remote_dirs WHERE job_id = ?1")
            .map_err(|e| format!("查询远端目录失败: {e}"))?;
        let rows = stmt
            .query_map(params![job_id], |r| r.get::<_, String>(0))
            .map_err(|e| format!("查询远端目录失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("读取远端目录失败: {e}"))
    }

    pub fn add_dir(&self, job_id: i64, path: &str) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "INSERT OR IGNORE INTO remote_dirs(job_id, path) VALUES(?1, ?2)",
            params![job_id, path],
        )
        .map_err(|e| format!("记录远端目录失败: {e}"))?;
        Ok(())
    }

    pub fn clear_dirs(&self, job_id: i64) -> Result<(), String> {
        let conn = self.lock();
        conn.execute("DELETE FROM remote_dirs WHERE job_id = ?1", params![job_id])
            .map_err(|e| format!("清空远端目录失败: {e}"))?;
        Ok(())
    }

    // ---------- 灾难恢复记录 ----------

    pub fn create_restore(&self, summary_json: &str, log_path: &str) -> Result<i64, String> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO restores(status, summary, started_at, log_path)
             VALUES('queued', ?1, ?2, ?3)",
            params![summary_json, now(), log_path],
        )
        .map_err(|e| format!("创建恢复记录失败: {e}"))?;
        Ok(conn.last_insert_rowid())
    }

    pub fn mark_restore_running(&self, id: i64) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "UPDATE restores SET status='running', started_at=?1 WHERE id=?2",
            params![now(), id],
        )
        .map_err(|e| format!("更新恢复状态失败: {e}"))?;
        Ok(())
    }

    pub fn update_restore_stats(&self, id: i64, stats: &RestoreStats) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "UPDATE restores SET stats=?1 WHERE id=?2",
            params![stats.to_json(), id],
        )
        .map_err(|e| format!("更新恢复进度失败: {e}"))?;
        Ok(())
    }

    pub fn finish_restore(
        &self,
        id: i64,
        status: &str,
        stats: &RestoreStats,
        error: Option<&str>,
    ) -> Result<(), String> {
        let conn = self.lock();
        conn.execute(
            "UPDATE restores SET status=?1, finished_at=?2, stats=?3, error=?4 WHERE id=?5",
            params![status, now(), stats.to_json(), error, id],
        )
        .map_err(|e| format!("更新恢复记录失败: {e}"))?;
        Ok(())
    }

    pub fn fail_stale_restores(&self) -> Result<usize, String> {
        let conn = self.lock();
        conn.execute(
            "UPDATE restores SET status='failed', finished_at=?1,
                    error='程序重启时恢复任务被中断'
             WHERE status IN ('queued', 'running')",
            params![now()],
        )
        .map_err(|e| format!("清理中断恢复记录失败: {e}"))
    }

    pub fn restore_by_id(&self, id: i64) -> Result<Option<RestoreRow>, String> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, status, summary, started_at, finished_at, stats, error, log_path
             FROM restores WHERE id = ?1",
            params![id],
            |r| {
                Ok(RestoreRow {
                    id: r.get(0)?,
                    status: r.get(1)?,
                    summary_json: r.get(2)?,
                    started_at: r.get(3)?,
                    finished_at: r.get(4)?,
                    stats_json: r.get(5)?,
                    error: r.get(6)?,
                    log_path: r.get(7)?,
                })
            },
        )
        .optional()
        .map_err(|e| format!("读取恢复记录失败: {e}"))
    }

    pub fn list_restores(&self, limit: i64) -> Result<Vec<RestoreRow>, String> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, status, summary, started_at, finished_at, stats, error, log_path
                 FROM restores ORDER BY id DESC LIMIT ?1",
            )
            .map_err(|e| format!("查询恢复记录失败: {e}"))?;
        let rows = stmt
            .query_map(params![limit], |r| {
                Ok(RestoreRow {
                    id: r.get(0)?,
                    status: r.get(1)?,
                    summary_json: r.get(2)?,
                    started_at: r.get(3)?,
                    finished_at: r.get(4)?,
                    stats_json: r.get(5)?,
                    error: r.get(6)?,
                    log_path: r.get(7)?,
                })
            })
            .map_err(|e| format!("查询恢复记录失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("读取恢复记录失败: {e}"))
    }
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn 设备容量按计划与首段统计并跟随索引变化() {
        let (_dir, store) = temp_store();
        let put = |job_id, rel: &str, size| {
            store.upsert_file(&FileRow {
                job_id, rel: rel.into(), size, mtime_ns: 0, sha1: None,
                remote_path: format!("/backup/{rel}"), updated_at: 0,
            }).unwrap();
        };
        put(1, "pc/D/a", 10);
        put(1, "pc/E/b", 0);
        put(1, "pc2/a", 4);
        put(1, "根文件", 99);
        put(2, "pc/D/a", 3);
        assert_eq!(store.mirror_usage(1).unwrap(), (4, 113));
        let usage = store.inbound_usage(1).unwrap();
        assert_eq!(usage.len(), 2);
        assert_eq!(usage["pc"], (2, 10));
        put(1, "pc/D/a", 20);
        assert_eq!(store.mirror_usage(1).unwrap(), (4, 123));
        assert_eq!(store.inbound_usage(1).unwrap()["pc"], (2, 20));
        store.delete_file_row(1, "pc/D/a").unwrap();
        assert_eq!(store.inbound_usage(1).unwrap()["pc"], (1, 0));
        store.clear_files(1).unwrap();
        assert!(store.inbound_usage(1).unwrap().is_empty());
        assert_eq!(store.mirror_usage(1).unwrap(), (0, 0));
        assert_eq!(store.inbound_usage(2).unwrap()["pc"], (1, 3));
    }

    #[test]
    fn mysql最新成功导出不计入失败轮次和历史版本() {
        let (_dir, store) = temp_store();
        let mut stats = RunStats::default();
        stats.mysql_sizes.insert("app".into(), 1024);
        stats.mysql_uploaded.insert("app".into(), 200);
        stats.uploaded = 1;
        stats.uploaded_bytes = 200;
        let id = store.start_run(1, "manual", "").unwrap();
        store.finish_run(id, "success", &stats, None).unwrap();
        store.add_archive(1, "/old", 100, None).unwrap();
        store.add_archive(1, "/new", 200, None).unwrap();
        store.add_archive(2, "/other", 400, None).unwrap();
        let id = store.start_run(1, "manual", "").unwrap();
        store.finish_run(id, "partial", &RunStats::default(), None).unwrap();
        let usage = store.archive_usage(1).unwrap();
        assert_eq!((usage.files, usage.bytes), (2, 300));
        let (_, latest) = usage.latest.unwrap();
        assert_eq!(latest.mysql_sizes["app"], 1024);
        assert_eq!(latest.mysql_uploaded["app"], 200);
        assert_eq!(latest.uploaded_bytes, 200);
    }

    #[test]
    fn mysql容量取最近一次非空采集结果() {
        let (_dir, store) = temp_store();
        let record = |status: &str, sizes: Option<std::collections::BTreeMap<String, u64>>| {
            let id = store.start_run(1, "manual", "").unwrap();
            let mut st = RunStats::default();
            if let Some(s) = sizes {
                st.mysql_sizes = s;
            }
            store.finish_run(id, status, &st, None).unwrap();
        };
        assert!(store.last_mysql_sizes(1).unwrap().is_none());

        let mut first = std::collections::BTreeMap::new();
        first.insert("app".to_string(), 1024u64);
        record("success", Some(first.clone()));

        // 新一轮还在运行（stats 尚未落库）时仍保留上一次容量
        store.start_run(1, "manual", "").unwrap();
        assert_eq!(store.last_mysql_sizes(1).unwrap().unwrap().1, first);

        // 空结果不覆盖历史有效值
        record("success", None);
        record("success", Some(std::collections::BTreeMap::new()));
        assert_eq!(store.last_mysql_sizes(1).unwrap().unwrap().1, first);

        // 新的有效采集覆盖旧值，互不影响其它任务
        let mut second = std::collections::BTreeMap::new();
        second.insert("blog".to_string(), 2048u64);
        record("partial", Some(second.clone()));
        assert_eq!(store.last_mysql_sizes(1).unwrap().unwrap().1, second);
        assert!(store.last_mysql_sizes(2).unwrap().is_none());
    }

    #[test]
    fn 升级受管设备保留心跳并区分新旧密钥() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v8.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE managed_devices (
                    id INTEGER PRIMARY KEY, job_id INTEGER, name TEXT, config TEXT, secret TEXT, seen INTEGER);
                 INSERT INTO managed_devices VALUES
                    (1,1,'pc','a','old',10),(2,1,'mac','a','old',NULL),(3,1,'nas','a',NULL,NULL);
                 PRAGMA user_version=8;",
            ).unwrap();
        }
        let store = Store::open(&path).unwrap();
        let rows = store.managed(None).unwrap();
        assert!(!rows[0].awaiting_first_poll);
        assert!(rows[1].awaiting_first_poll);
        assert!(!rows[2].awaiting_first_poll);
        // 在换钥读、写之间到达的心跳也要保留。
        store.heartbeat(&rows[0]).unwrap();
        let seen = store.managed(Some(1)).unwrap()[0].seen;
        assert!(seen.unwrap() > 10);
        store.update_managed(&rows[0], "b", Some("new")).unwrap();
        assert!(store.heartbeat(&rows[0]).is_err());
        drop(store);
        let store = Store::open(&path).unwrap();
        let pending = store.managed(Some(1)).unwrap().pop().unwrap();
        assert_eq!(pending.seen, seen);
        assert!(pending.awaiting_first_poll);
        store.update_managed(&pending, "c", Some("new")).unwrap();
        let edited = store.managed(Some(1)).unwrap().pop().unwrap();
        assert!(edited.awaiting_first_poll);
        store.heartbeat(&edited).unwrap();
        assert!(!store.managed(Some(1)).unwrap()[0].awaiting_first_poll);
        store.update_managed(&edited, "d", None).unwrap();
        let revoked = store.managed(Some(1)).unwrap().pop().unwrap();
        assert!(revoked.seen.is_none() && !revoked.awaiting_first_poll);
    }

    #[test]
    fn 旧库从_v2_和_v3_升级到_v9_保留数据() {
        // 两个旧版本的表结构：v2 没有 marker_consumed / secret / last_success_at，
        // v3 有 marker_consumed 但设备表还没有回执密钥与最近成功时间。
        // 升级必须幂等、不丢数据，终态账本要补成「已消费」，旧设备信任保持原样。
        for v3 in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.db");
            {
                let conn = rusqlite::Connection::open(&path).unwrap();
                conn.execute_batch(
                    r#"
                    CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                    CREATE TABLE destinations (
                        id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE,
                        kind TEXT NOT NULL, config TEXT NOT NULL, secret TEXT,
                        created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
                    CREATE TABLE jobs (
                        id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE,
                        enabled INTEGER NOT NULL, kind TEXT NOT NULL, destination_id INTEGER NOT NULL,
                        remote_dir TEXT NOT NULL, cron TEXT, keep INTEGER, options TEXT NOT NULL,
                        secret TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
                    CREATE TABLE files (
                        job_id INTEGER NOT NULL, rel TEXT NOT NULL, size INTEGER NOT NULL,
                        mtime_ns INTEGER NOT NULL, sha1 TEXT, remote_path TEXT NOT NULL,
                        updated_at INTEGER NOT NULL, PRIMARY KEY (job_id, rel));
                    CREATE TABLE inbound_devices (
                        job_id INTEGER NOT NULL, name TEXT NOT NULL, note TEXT,
                        created_at INTEGER NOT NULL, last_seen_at INTEGER,
                        trusted INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (job_id, name));
                    CREATE TABLE inbound_tombstones (
                        id INTEGER PRIMARY KEY AUTOINCREMENT, job_id INTEGER NOT NULL,
                        rel TEXT NOT NULL, device TEXT, marker_path TEXT NOT NULL,
                        source TEXT NOT NULL, status TEXT NOT NULL, reason TEXT,
                        created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
                    INSERT INTO destinations(name,kind,config,created_at,updated_at)
                        VALUES('d','clouddrive2','{}',1,1);
                    INSERT INTO jobs(name,enabled,kind,destination_id,remote_dir,options,created_at,updated_at)
                        VALUES('j',1,'mirror',1,'/115open/inbox','{}',1,1);
                    INSERT INTO files(job_id,rel,size,mtime_ns,remote_path,updated_at)
                        VALUES(1,'pc/a.txt',3,111,'/115open/inbox/pc/a.txt',1);
                    INSERT INTO inbound_devices(job_id,name,created_at,trusted)
                        VALUES(1,'pc',1,1),(1,'phone',1,0);
                    INSERT INTO inbound_tombstones(job_id,rel,marker_path,source,status,created_at,updated_at)
                        VALUES(1,'pc/a.txt','m','marker','deleted',1,1),
                              (1,'pc/b.txt','m','marker','pending',1,1);
                    "#,
                )
                .unwrap();
                if v3 {
                    conn.execute_batch(
                        "ALTER TABLE inbound_tombstones ADD COLUMN marker_consumed INTEGER NOT NULL DEFAULT 0;
                         UPDATE inbound_tombstones SET marker_consumed=1 WHERE status IN ('deleted','skipped');",
                    )
                    .unwrap();
                }
                conn.pragma_update(None, "user_version", if v3 { 3 } else { 2 })
                    .unwrap();
            }

            let store = Store::open(&path).unwrap();
            let version: i32 = {
                let conn = store.lock();
                conn.pragma_query_value(None, "user_version", |r| r.get(0))
                    .unwrap()
            };
            assert_eq!(version, 9);

            // 原有数据都在
            assert_eq!(store.load_files(1).unwrap().len(), 1);
            let devices = store.list_inbound_devices(1).unwrap();
            assert_eq!(devices.len(), 2);
            assert!(devices.iter().find(|d| d.name == "pc").unwrap().trusted);
            assert!(!devices.iter().find(|d| d.name == "phone").unwrap().trusted);

            // 终态账本补成已消费，pending 仍是待处理
            let rows = store.list_tombstones(1, None, 50).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(
                store.list_open_tombstones(1).unwrap().len(),
                1,
                "只有 pending 是未终态"
            );

            // 新列可用：设备回执密钥
            store.set_receipt_secret(1, "pc", Some("sealed")).unwrap();
            assert_eq!(
                store.receipt_secret(1, "pc").unwrap().as_deref(),
                Some("sealed")
            );

            // 再打开一次仍是 v9（幂等）
            drop(store);
            let store = Store::open(&path).unwrap();
            let version: i32 = {
                let conn = store.lock();
                conn.pragma_query_value(None, "user_version", |r| r.get(0))
                    .unwrap()
            };
            assert_eq!(version, 9);
            assert_eq!(store.receipt_secret(1, "pc").unwrap().as_deref(), Some("sealed"));
        }
    }

    #[test]
    fn 入站源读写与清除() {
        let (_dir, store) = temp_store();
        assert!(store.inbound_source().is_none());

        let src = crate::model::InboundSource {
            path: "/upload".into(),
            defaults: crate::model::InboundOptions {
                isolate_after: 5,
                budget_bytes: 1024,
                ..Default::default()
            },
        };
        store.set_inbound_source(&src).unwrap();
        let back = store.inbound_source().unwrap();
        assert_eq!(back.path, "/upload");
        assert_eq!(back.defaults.isolate_after, 5);
        assert_eq!(back.defaults.budget_bytes, 1024);

        store.clear_inbound_source().unwrap();
        assert!(store.inbound_source().is_none());
    }

    #[test]
    fn 入站源损坏按未配置处理() {
        // 这个设置只提供新建队列的默认值，坏掉不该让入站页整个报错
        let (_dir, store) = temp_store();
        store
            .set_setting(crate::model::InboundSource::SETTING_KEY, "not json")
            .unwrap();
        assert!(store.inbound_source().is_none());
    }

    #[test]
    fn 变更备份位置不复用旧索引或待清理项() {
        let (_dir, store) = temp_store();
        let old = r#"{"address":"http://a:19798","root":"/disk"}"#;
        let new = r#"{"address":"http://b:19798","root":"/disk"}"#;
        let moved_root = r#"{"address":"http://a:19798","root":"/disk/backup"}"#;
        let a = store
            .insert_destination("甲", "clouddrive2", old, None)
            .unwrap();
        let b = store
            .insert_destination("乙", "clouddrive2", new, None)
            .unwrap();
        let root = "/disk/backup";
        let id = store
            .insert_job("任务", false, "mirror", a, root, None, None, "{}", None)
            .unwrap();
        let edit = |dest, path: &str| {
            store.update_job(id, "改名", false, dest, path, None, None, "{}", None)
        };
        // 新建或导入后从未写入的任务可调整位置。
        edit(b, root).unwrap();
        edit(a, root).unwrap();
        store
            .upsert_file(&crate::jobs::index_row(id, "x", 7, 1, "/disk/backup/x"))
            .unwrap();
        assert!(edit(b, root).is_err());
        assert!(edit(a, "/disk/elsewhere").is_err());
        assert!(store.update_destination(a, "甲", new, None).is_err());
        assert_eq!(store.get_job(id).unwrap().unwrap().destination_id, a);
        assert_eq!(store.get_destination(a).unwrap().unwrap().config_json, old);
        // 原 CD2 下的清单迁移、改名、轮换凭据仍可保存。
        store
            .update_destination(a, "新名称", moved_root, Some("sealed"))
            .unwrap();
        edit(a, root).unwrap();
        assert_eq!(store.mirror_usage(id).unwrap(), (1, 7));
        store.clear_files(id).unwrap();
        store.add_dir(id, root).unwrap();
        assert!(edit(b, root).is_err());
        assert_eq!(store.load_dirs(id).unwrap().len(), 1);
        store.clear_dirs(id).unwrap();
        let pending = store.add_pending(id, "/disk/backup/x.bmpart").unwrap();
        assert!(edit(b, root).is_err());
        assert_eq!(store.list_pending(id).unwrap().len(), 1);
        store.remove_pending(pending).unwrap();
        store
            .add_archive(id, "/disk/backup/old.tar.zst", 42, None)
            .unwrap();
        assert!(edit(b, root).is_err());
        assert_eq!(store.list_archives(id).unwrap().len(), 1);
    }

    #[test]
    fn 目的地增删改查() {
        let (_dir, store) = temp_store();
        let id = store
            .insert_destination(
                "nas-cd2",
                "clouddrive2",
                r#"{"address":"http://x:19798","root":"/115open"}"#,
                Some("sealed"),
            )
            .unwrap();
        let row = store.get_destination(id).unwrap().unwrap();
        assert_eq!(row.name, "nas-cd2");
        assert_eq!(row.secret_sealed.as_deref(), Some("sealed"));
        // 不带 secret 的更新保留旧密文
        store
            .update_destination(id, "nas-cd2", row.config_json.as_str(), None)
            .unwrap();
        assert_eq!(
            store
                .get_destination(id)
                .unwrap()
                .unwrap()
                .secret_sealed
                .as_deref(),
            Some("sealed")
        );
        store.delete_destination(id).unwrap();
        assert!(store.get_destination(id).unwrap().is_none());
    }

    #[test]
    fn 有任务引用时不许删目的地() {
        let (_dir, store) = temp_store();
        let id = store
            .insert_destination("d", "clouddrive2", "{}", None)
            .unwrap();
        store
            .insert_job(
                "j",
                true,
                "mirror",
                id,
                "/115open/a",
                None,
                None,
                "{}",
                None,
            )
            .unwrap();
        assert!(store.delete_destination(id).is_err());
    }

    #[test]
    fn 索引覆盖写幂等() {
        let (_dir, store) = temp_store();
        let mut row = FileRow {
            job_id: 1,
            rel: "a/b.mkv".into(),
            size: 10,
            mtime_ns: 123,
            sha1: Some("aa".into()),
            remote_path: "/115open/x/a/b.mkv".into(),
            updated_at: now(),
        };
        store.upsert_file(&row).unwrap();
        row.size = 20;
        row.sha1 = Some("bb".into());
        store.upsert_file(&row).unwrap();
        let all = store.load_files(1).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].size, 20);
        assert_eq!(all[0].sha1.as_deref(), Some("bb"));
    }

    #[test]
    fn 中断记录启动时被标失败() {
        let (_dir, store) = temp_store();
        let id = store.start_run(1, "manual", "/tmp/x.log").unwrap();
        assert_eq!(store.fail_stale_runs().unwrap(), 1);
        let run = store.run_by_id(id).unwrap().unwrap();
        assert_eq!(run.status, "failed");
    }

    #[test]
    fn 策略默认与覆盖() {
        let (_dir, store) = temp_store();
        assert_eq!(store.policy().file_gap_ms, 300);
        let mut p = store.policy();
        p.poll_ms = 4000;
        store.set_policy(&p).unwrap();
        assert_eq!(store.policy().poll_ms, 4000);
    }

    #[test]
    fn 恢复记录读写与重启中断清理() {
        let (_dir, store) = temp_store();
        let id = store
            .create_restore(
                r#"{"address":"http://x:19798","root":"/115open"}"#,
                "/tmp/r.log",
            )
            .unwrap();
        let row = store.restore_by_id(id).unwrap().unwrap();
        assert_eq!(row.status, "queued");
        store.mark_restore_running(id).unwrap();
        assert_eq!(store.restore_by_id(id).unwrap().unwrap().status, "running");

        let stats = RestoreStats {
            items_total: 2,
            items_done: 1,
            files_restored: 3,
            bytes_restored: 1024,
            ..Default::default()
        };
        store.update_restore_stats(id, &stats).unwrap();
        assert_eq!(store.list_restores(10).unwrap().len(), 1);

        assert_eq!(store.fail_stale_restores().unwrap(), 1);
        let failed = store.restore_by_id(id).unwrap().unwrap();
        assert_eq!(failed.status, "failed");
        assert!(failed.finished_at.is_some());
    }
}
