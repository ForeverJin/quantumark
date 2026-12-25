// 仪表盘只读 NAS 中转目录。云端统计仍由文件索引提供，不列远端目录。
use super::{fmt_ts, mirror, now};
use crate::jobs::{inbound, walk_local};
use crate::model::{JobRow, MirrorOptions, device_of};
use crate::store::Store;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, atomic::AtomicBool};
use std::time::{Duration, Instant};

pub(super) type Details = BTreeMap<String, Value>;

#[derive(Default, Serialize)]
struct Pending {
    files: u64,
    bytes: u64,
    failed: u64,
    quarantined: u64,
}

fn scan(store: &Store, id: i64, opts: MirrorOptions) -> Result<Value, String> {
    let root = Path::new(&opts.source);
    if root.is_symlink() {
        return Err("中转路径是符号链接".into());
    }
    let failures: HashMap<_, _> = store
        .load_inbound_failures(id)?
        .into_iter()
        .map(|f| (f.rel.clone(), f))
        .collect();
    let mut devices = BTreeMap::<String, Pending>::new();
    let result = walk_local(
        root,
        &mirror::compile(&opts.include)?,
        &mirror::compile(&opts.exclude)?,
        &AtomicBool::new(false),
        true,
        |file| {
            if inbound::is_partial(&file.rel) {
                return;
            }
            // 根目录文件单独列出，不能算到任意一台设备上。
            let key = device_of(&file.rel).unwrap_or("");
            let row = devices.entry(key.to_owned()).or_default();
            row.files += 1;
            row.bytes = row.bytes.saturating_add(file.size.max(0) as u64);
            if let Some(f) = failures.get(&file.rel)
                && f.last_size == file.size
                && f.last_mtime_ns == file.mtime_ns
            {
                row.failed += 1;
                if f.quarantined {
                    row.quarantined += 1;
                }
            }
        },
    )?;
    Ok(json!({"devices":devices,"incomplete":result.unreadable>0,"at":fmt_ts(now())}))
}

#[derive(Default)]
pub struct Cache(Arc<Mutex<HashMap<i64, Entry>>>);

struct Entry {
    key: Value,
    at: Instant,
    scanning: bool,
    snapshot: Value,
}

impl Cache {
    // 多个浏览器共享同一份快照。启动扫描后立即返回，慢盘不会阻塞仪表盘。
    pub(super) fn snapshot(
        &self,
        store: &Arc<Store>,
        job: &JobRow,
        opts: MirrorOptions,
        view: &Value,
        details: &Details,
    ) -> Value {
        let mut cache = self.0.lock().unwrap();
        let id = job.id;
        if view["waiting_for_push"] == true {
            cache.remove(&id);
            return json!({"devices":{}});
        }
        let ttl = if view["running"] == true { 15 } else { 60 };
        let report = details
            .values()
            .filter_map(|d| d["reported_at"].as_str())
            .max();
        let key = json!([
            job.options_json,
            view["running"],
            view["last_run"]["id"],
            view["last_run"]["status"],
            report
        ]);
        cache.retain(|_, e| e.scanning || e.at.elapsed() < Duration::from_secs(600));
        let entry = cache.entry(id).or_insert_with(|| Entry {
            key: Value::Null,
            at: Instant::now(),
            scanning: false,
            snapshot: Value::Null,
        });
        if entry.scanning {
            return if entry.key == key {
                entry.snapshot.clone()
            } else {
                Value::Null
            };
        }
        if entry.key != key {
            entry.key = key.clone();
            entry.snapshot = Value::Null;
        } else if entry.at.elapsed() < Duration::from_secs(ttl) {
            return entry.snapshot.clone();
        }
        entry.scanning = true;
        let shared = self.0.clone();
        let store = store.clone();
        tokio::task::spawn_blocking(move || {
            let value = scan(&store, id, opts)
                .unwrap_or_else(|_| json!({"unavailable":true,"at":fmt_ts(now())}));
            if let Some(current) = shared.lock().unwrap().get_mut(&id)
                && current.key == key
            {
                current.snapshot = value;
                current.scanning = false;
                current.at = Instant::now();
            }
        });
        entry.snapshot.clone()
    }
}
