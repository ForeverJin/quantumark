//! 并发采样写入 CD2 的流量，云端提交数仍取运行统计。
use super::*;
use serde_json::{Value, json};
use std::sync::atomic::AtomicU64;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Meter {
    previous: u64,
    current: Vec<Stream>,
    sample: Option<(Instant, u64)>,
    rate: Option<u64>,
}

struct Stream {
    rel: String,
    total: u64,
    bytes: Arc<AtomicU64>,
    sample: (Instant, u64),
    rate: Option<u64>,
}

impl Stream {
    fn sample_bytes(&mut self) -> u64 {
        let done = self.bytes.load(Ordering::Relaxed);
        let (at, base) = self.sample;
        let elapsed = at.elapsed().as_secs_f64();
        if elapsed >= 1. {
            self.rate = Some((done.saturating_sub(base) as f64 / elapsed) as u64);
            self.sample = (Instant::now(), done);
        }
        done
    }
}

impl Meter {
    // 上传方释放计数器后再结算，避免新文件开始时漏记仍在写入的流量。
    fn settle(&mut self) {
        self.current.retain(|stream| {
            if Arc::strong_count(&stream.bytes) > 1 {
                return true;
            }
            self.previous = self
                .previous
                .saturating_add(stream.bytes.load(Ordering::Relaxed));
            false
        });
    }
}

impl RunCtx {
    pub fn upload_counter(&self) -> Arc<AtomicU64> {
        self.file_counter("", 0)
    }

    pub fn file_counter(&self, rel: &str, total: u64) -> Arc<AtomicU64> {
        let mut m = self
            .inner
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        m.settle();
        m.sample.get_or_insert((Instant::now(), 0));
        let bytes = Arc::new(AtomicU64::new(0));
        m.current.push(Stream {
            rel: rel.into(),
            total,
            bytes: bytes.clone(),
            sample: (Instant::now(), 0),
            rate: None,
        });
        bytes
    }
    pub fn file_progress(&self, rel: &str, size: u64) -> Option<Value> {
        let mut meter = self
            .inner
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        meter.settle();
        let stream = meter
            .current
            .iter_mut()
            .find(|s| s.rel == rel && s.total == size)?;
        let done = stream.sample_bytes();
        Some(json!({"phase":"writing_cd2","done":done,"speed":stream.rate.unwrap_or(0)}))
    }

    pub fn progress(&self) -> Value {
        let stats = self.stats_snapshot();
        let mut m = self
            .inner
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        m.settle();
        let mut sent = m.previous;
        let mut streams = Vec::new();
        for stream in &mut m.current {
            let done = stream.sample_bytes();
            sent = sent.saturating_add(done);
            if !stream.rel.is_empty() {
                streams.push(json!({"name":stream.rel.rsplit('/').next(),"done":done,
                    "size":stream.total,"speed":stream.rate}));
            }
        }
        if let Some((at, base)) = m.sample {
            let elapsed = at.elapsed().as_secs_f64();
            if elapsed >= 1. {
                m.rate = Some((sent.saturating_sub(base) as f64 / elapsed) as u64);
                m.sample = Some((Instant::now(), sent));
            }
        }
        let total = stats.pending_initial_files;
        let remaining = stats.pending_initial_bytes.map(|n| n.saturating_sub(sent));
        let eta = remaining
            .filter(|&b| b > 0)
            .zip(m.rate.filter(|&s| s > 0))
            .map(|(b, s)| b.div_ceil(s));
        json!({"streams":streams,"speed_bps":m.rate,"eta_seconds":eta,"pending_bytes":remaining,"sent_bytes":sent,
            "total_files":total,"processed_files":stats.uploaded,"pending_files":total.map(|n|n.saturating_sub(stats.uploaded))})
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::*;
    use super::*;
    #[test]
    fn 多文件流量累计且不提前声明提交() {
        let (ctx, _dir) = test_ctx(fast_policy());
        ctx.with_stats(|s| {
            s.pending_initial_bytes = Some(30);
            s.pending_initial_files = Some(2);
        });
        let first = ctx.file_counter("dev/a", 10);
        let second = ctx.file_counter("dev/b", 20);
        first.store(10, Ordering::Relaxed);
        second.store(17, Ordering::Relaxed);
        assert_eq!(ctx.progress()["streams"][1]["done"], 17);
        assert_eq!(ctx.file_progress("dev/a", 10).unwrap()["done"], 10);
        assert!(ctx.file_progress("other/a", 10).is_none());
        drop(first);
        assert!(ctx.file_progress("dev/a", 10).is_none());
        assert_eq!(ctx.progress()["streams"][0]["name"], "b");
        drop(second);
        assert_eq!(ctx.progress()["pending_bytes"], 3);
        assert_eq!(ctx.progress()["pending_files"], 2);
    }
}
