//! 按文件接力采样写入 CD2 的流量，云端提交数仍取运行统计。
use super::*;
use serde_json::{Value, json};
use std::sync::atomic::AtomicU64;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Meter {
    previous: u64,
    current: Arc<AtomicU64>,
    sample: Option<(Instant, u64)>,
    rate: Option<u64>,
}

impl RunCtx {
    pub fn upload_counter(&self) -> Arc<AtomicU64> {
        let mut m = self
            .inner
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        m.previous = m.previous.saturating_add(m.current.load(Ordering::Relaxed));
        m.sample.get_or_insert((Instant::now(), 0));
        m.current = Arc::default();
        m.current.clone()
    }
    pub fn progress(&self) -> Value {
        let stats = self.stats_snapshot();
        let mut m = self
            .inner
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let sent = m.previous.saturating_add(m.current.load(Ordering::Relaxed));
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
        json!({"speed_bps":m.rate,"eta_seconds":eta,"pending_bytes":remaining,"sent_bytes":sent,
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
        ctx.upload_counter().store(10, Ordering::Relaxed);
        ctx.upload_counter().store(17, Ordering::Relaxed);
        assert_eq!(ctx.progress()["pending_bytes"], 3);
        assert_eq!(ctx.progress()["pending_files"], 2);
    }
}
